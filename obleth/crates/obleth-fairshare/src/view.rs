//! The cluster-wide view of fairshare, for dashboards.
//!
//! With shared slots, pool sizes and caps hold across every replica, but each
//! replica keeps its own queue, and decides on its own who goes next unless
//! they have one order ([`crate::cluster`]). One replica's snapshot therefore shows the cluster-wide pool size next to only
//! its own share of the work: a tenant holding every slot of a pool across
//! three replicas reads as holding a third of it, and the requests queued on
//! the other two are not there at all.
//!
//! So that a dashboard can show the whole fleet, each replica periodically
//! publishes a compact [`ReplicaView`] of its scheduler (per pool: what each
//! group, tenant and key has running and waiting) through its
//! [`crate::SharedSlots`] backend, under its own replica id and with a short
//! expiry. [`crate::FairShare::cluster_snapshot`] reads the views of the other
//! live replicas, adds this replica's current one, and merges them with
//! [`merge_views`] into pools of the same shape as a replica's own snapshot.
//! Shares are recomputed from the merged active set with [`pool_shares`], the
//! split the scheduler itself reports, so a merged pool reads exactly as one
//! replica would if it held all of the fleet's work.
//!
//! While one order decides for all replicas, the views only say which pools,
//! tenants and keys there are. What each has running and waiting and where it
//! stands is then read from the order itself, so it is the same whichever
//! replica answers and what the next slot goes by. Requests that a replica
//! has not put in the cluster's line yet, which the order does not know of,
//! are added from the views ([`Unlined`]).
//!
//! A view lists only the pools with work, and in them only the tenants and
//! keys with a request running or waiting. It is bounded: at most
//! [`VIEW_MAX_TENANTS_PER_POOL`] tenants and [`VIEW_MAX_KEYS_PER_POOL`] keys
//! per pool, and [`VIEW_MAX_TENANTS`] and [`VIEW_MAX_KEYS`] over every pool,
//! the busiest first. Pool and group totals are always complete.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use obleth_config::FairshareAlgorithm;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    cluster::OrderUsage, group_slot_caps, pool_shares, EndUser, GroupFairshare, KeyFairshare,
    ModelPoolFairshare, OrderState, PartState, PoolKey, ShareKey, ShareTenant, TenantFairshare,
};

/// The [`ReplicaView`] format this build writes. Readers skip a view they
/// cannot parse, so a mixed-version fleet degrades to fewer replicas
/// reporting rather than to a failed read.
pub const VIEW_VERSION: u32 = 1;
/// Most tenants one pool lists in a view.
pub const VIEW_MAX_TENANTS_PER_POOL: usize = 512;
/// Most keys one pool lists in a view.
pub const VIEW_MAX_KEYS_PER_POOL: usize = 128;
/// Most tenant entries in a view, over every pool.
pub const VIEW_MAX_TENANTS: usize = 2048;
/// Most key entries in a view, over every pool.
pub const VIEW_MAX_KEYS: usize = 512;

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// One replica's scheduler state, as it publishes it for the cluster view.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReplicaView {
    #[serde(default)]
    pub version: u32,
    /// Pools with a request running or waiting on this replica.
    #[serde(default)]
    pub pools: Vec<ReplicaPoolView>,
    /// Its part in one order for all replicas, if it is configured for that.
    /// A replica that predates the order sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<OrderPart>,
}

/// A replica's part in the cluster's order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderPart {
    pub algorithm: FairshareAlgorithm,
    pub state: PartState,
}

/// Requests that wait on a replica and are not in the cluster's line yet: they
/// arrived a moment ago, or their model's servers have no room for them. They
/// are among the `queued` of the pool and of who they belong to.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Unlined {
    pub queued: usize,
    #[serde(default)]
    pub groups: BTreeMap<String, usize>,
    /// Of the tenants and keys the pool lists.
    #[serde(default)]
    pub tenants: BTreeMap<Uuid, usize>,
    #[serde(default)]
    pub keys: BTreeMap<Uuid, usize>,
}

/// One pool in a [`ReplicaView`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReplicaPoolView {
    /// The pool's [`PoolKey::slot_id`].
    pub pool: String,
    /// The pool size as configured (cluster-wide).
    pub configured_cap: usize,
    pub in_flight: usize,
    /// The pool slots those requests hold: `in_flight`, or more in a
    /// background pool with long prompts. A replica that predates the field
    /// sends none, read as `in_flight`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub slots: usize,
    pub queued: usize,
    /// Groups with a request running or waiting.
    #[serde(default)]
    pub groups: Vec<ReplicaGroupView>,
    /// Tenants with a request running or waiting, busiest first.
    #[serde(default)]
    pub tenants: Vec<ReplicaTenantView>,
    /// Keys with a request running or waiting, busiest first.
    #[serde(default)]
    pub keys: Vec<ReplicaKeyView>,
    /// Active tenants left out by the bounds.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted_tenants: usize,
    /// Active keys left out by the bounds.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted_keys: usize,
    /// While the cluster's order decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlined: Option<Unlined>,
}

/// A group in a [`ReplicaPoolView`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReplicaGroupView {
    pub name: String,
    pub weight: i64,
    pub in_flight: usize,
    pub queued: usize,
    /// The group's score here (see [`GroupFairshare::served_tokens`]).
    #[serde(default)]
    pub served: f64,
}

/// A tenant in a [`ReplicaPoolView`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReplicaTenantView {
    pub id: Uuid,
    pub group: String,
    pub weight: i64,
    /// The tenant's configured per-model cap, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap: Option<usize>,
    pub in_flight: usize,
    pub queued: usize,
    /// The tenant's score here, the `served_tokens` of this replica's own
    /// snapshot: service in this busy period plus the virtual time it was
    /// placed at.
    #[serde(default)]
    pub served: f64,
}

/// A key in a [`ReplicaPoolView`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReplicaKeyView {
    pub id: Uuid,
    pub tenant: Uuid,
    pub weight: i64,
    /// The key's configured per-model cap, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap: Option<usize>,
    pub in_flight: usize,
    pub queued: usize,
    /// The key's service score here (see [`KeyFairshare::served_tokens`]).
    #[serde(default)]
    pub served: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_user: Option<EndUser>,
}

/// Another live replica's last published view.
#[derive(Debug, Clone, PartialEq)]
pub struct PeerView {
    /// The replica's id (its heartbeat identity).
    pub instance: String,
    pub view: ReplicaView,
    /// How long ago it was published, by the backend's clock.
    pub age_ms: u64,
}

/// What [`crate::SharedSlots::peer_views`] returns.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PeerViews {
    /// Live replicas the backend knows of, the caller included when it is
    /// live itself.
    pub live: usize,
    /// The views of the other live replicas that have one. A live replica
    /// with no view yet (just started) or an unreadable one is left out.
    pub views: Vec<PeerView>,
}

/// Every live replica's scheduler state, merged (see the module docs).
#[derive(Debug, Clone)]
pub struct ClusterSnapshot {
    /// Pools with work on any replica, plus every pool this replica has,
    /// counted across the replicas in `replicas_reporting`. Each pool's
    /// `cap` is its configured size and `cluster_in_flight` is `None`.
    pub pools: Vec<ModelPoolFairshare>,
    /// Live replicas, this one included.
    pub replicas_live: usize,
    /// Replicas whose state the pools include: this one and every other live
    /// replica with a published view.
    pub replicas_reporting: usize,
    /// Age of the oldest view included, in ms; 0 with this replica alone.
    pub max_age_ms: u64,
    /// Which order decides who goes next.
    pub order: OrderState,
    /// The pools' figures are the cluster's order's own. Not while each
    /// replica decides for itself, nor if they could not be read.
    pub ordered: bool,
}

/// Which order this replica and those behind `peers` are served in. `known` is
/// what this one knows by itself ([`crate::Stats::order_state`]).
pub(crate) fn order_state(
    known: OrderState,
    algorithm: FairshareAlgorithm,
    peers: &PeerViews,
) -> OrderState {
    if known != OrderState::Starting {
        return known;
    }
    let parts = || peers.views.iter().map(|p| p.view.order);
    let any = |state| parts().flatten().any(|part| part.state == state);
    let without = parts().filter(|part| part.is_none_or(|p| p.algorithm != algorithm));
    match without.count() {
        _ if any(PartState::Overloaded) => OrderState::Overloaded,
        _ if any(PartState::Failing) => OrderState::Failing,
        0 => known,
        n => OrderState::Waiting(n),
    }
}

/// Room left for tenant and key entries while a view is built.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ViewBudget {
    pub tenants: usize,
    pub keys: usize,
}

impl Default for ViewBudget {
    fn default() -> Self {
        ViewBudget {
            tenants: VIEW_MAX_TENANTS,
            keys: VIEW_MAX_KEYS,
        }
    }
}

/// Keep the busiest `limit` entries of `items` (by `load`, then id, so the
/// cut is stable), returning how many were dropped.
pub(crate) fn keep_busiest<T>(
    items: &mut Vec<T>,
    limit: usize,
    load: impl Fn(&T) -> (usize, Uuid),
) -> usize {
    items.sort_by(|a, b| {
        let (la, ia) = load(a);
        let (lb, ib) = load(b);
        lb.cmp(&la).then(ia.cmp(&ib))
    });
    let dropped = items.len().saturating_sub(limit);
    items.truncate(limit);
    dropped
}

#[derive(Default)]
struct GroupAcc {
    weight: Option<i64>,
    in_flight: usize,
    queued: usize,
    served: f64,
}

struct TenantAcc {
    group: String,
    weight: i64,
    cap: Option<usize>,
    in_flight: usize,
    queued: usize,
    served: f64,
}

struct KeyAcc {
    tenant: Uuid,
    weight: i64,
    cap: Option<usize>,
    in_flight: usize,
    queued: usize,
    served: f64,
    end_user: Option<EndUser>,
}

#[derive(Default)]
struct PoolAcc {
    configured_cap: Option<usize>,
    in_flight: usize,
    slots: usize,
    queued: usize,
    groups: BTreeMap<String, GroupAcc>,
    tenants: HashMap<Uuid, TenantAcc>,
    keys: HashMap<Uuid, KeyAcc>,
    unlined: Unlined,
}

impl PoolAcc {
    fn add_unlined(&mut self, more: &Unlined) {
        self.unlined.queued += more.queued;
        for (name, n) in &more.groups {
            *self.unlined.groups.entry(name.clone()).or_default() += n;
        }
        for (all, more) in [
            (&mut self.unlined.tenants, &more.tenants),
            (&mut self.unlined.keys, &more.keys),
        ] {
            for (id, n) in more {
                *all.entry(*id).or_default() += n;
            }
        }
    }

    /// Everything as the cluster's order has it, and in addition who is not in
    /// its line yet. It does not know those who had requests running before it
    /// began and none waiting since: they stand at the clock, where they would
    /// start, with as many running as the views say. Of a pool nobody has
    /// waited or run in since, it knows nothing, and the views stand.
    fn follow(&mut self, algorithm: FairshareAlgorithm, usage: &OrderUsage) {
        if usage.ledger == 0 {
            return;
        }
        self.in_flight = usage.requests;
        self.slots = usage.counts.slots;
        self.queued = waiting(usage.counts.waiting, self.unlined.queued, self.queued);
        let anyone_runs = usage.requests > 0;

        let groups: HashMap<&str, _> = usage.groups.iter().map(|g| (&*g.name, g)).collect();
        let known: HashMap<Uuid, _> = usage.tenants.iter().map(|t| (t.id, t)).collect();
        let mut unknown: HashMap<String, usize> = HashMap::new();
        for (id, t) in &mut self.tenants {
            let unlined = self.unlined.tenants.get(id).copied().unwrap_or(0);
            let standing = match known.get(id) {
                Some(u) => {
                    (t.group, t.weight) = (u.group.clone(), u.weight);
                    t.queued = waiting(u.waiting, unlined, t.queued);
                    t.in_flight = u.running;
                    u.standing
                }
                None => {
                    t.queued = unlined;
                    if anyone_runs {
                        *unknown.entry(t.group.clone()).or_default() += t.in_flight;
                    } else {
                        t.in_flight = 0;
                    }
                    match algorithm {
                        FairshareAlgorithm::Weighted => usage.clock,
                        FairshareAlgorithm::Hierarchical => {
                            groups.get(&*t.group).map_or(0.0, |g| g.clock)
                        }
                    }
                }
            };
            t.served = standing * t.weight as f64;
        }
        for name in known.values().map(|t| &t.group) {
            self.groups.entry(name.clone()).or_default();
        }
        for (name, g) in &mut self.groups {
            let unlined = self.unlined.groups.get(name).copied().unwrap_or(0);
            let others = unknown.get(name).copied().unwrap_or(0);
            let weight = g.weight.unwrap_or(crate::DEFAULT_GROUP_WEIGHT);
            let known = groups.get(&**name);
            g.in_flight = others + known.map_or(0, |u| u.running);
            g.queued = waiting(known.map_or(0, |u| u.waiting), unlined, g.queued);
            g.served = usage.group_clock * weight as f64;
            if let Some(u) = known {
                g.weight = Some(u.weight);
                g.served = u.standing * u.weight as f64;
            }
        }
        let of_keys: HashMap<Uuid, _> = usage.keys.iter().map(|k| (k.id, k)).collect();
        for (id, k) in &mut self.keys {
            let unlined = self.unlined.keys.get(id).copied().unwrap_or(0);
            let standing = match of_keys.get(id) {
                Some(u) => {
                    (k.tenant, k.weight) = (u.tenant, u.weight);
                    k.queued = waiting(u.waiting, unlined, k.queued);
                    k.in_flight = u.running;
                    u.standing
                }
                None => {
                    k.queued = unlined;
                    if !anyone_runs {
                        k.in_flight = 0;
                    }
                    known.get(&k.tenant).map_or(0.0, |t| t.key_clock)
                }
            };
            k.served = standing * k.weight as f64;
        }
        // Done since their gateway said so.
        self.tenants.retain(|_, t| t.in_flight + t.queued > 0);
        self.groups.retain(|_, g| g.in_flight + g.queued > 0);
        self.keys.retain(|_, k| k.in_flight + k.queued > 0);
    }
}

/// How many wait: `lined` in the order's line and `unlined` beside it. The
/// second is as old as the view that says so, and most of them have been lined
/// up since; counted twice, the sum goes over `seen`, all that the views had
/// waiting.
fn waiting(lined: usize, unlined: usize, seen: usize) -> usize {
    (lined + unlined).min(lined.max(seen))
}

/// The order of a pool's tenant and key rows, in a replica's snapshot and a
/// merged one alike: lowest share score first (next in line), ties by id so
/// equal scores keep their places between polls.
pub(crate) fn share_order(
    a_score: f64,
    a_id: Uuid,
    b_score: f64,
    b_id: Uuid,
) -> std::cmp::Ordering {
    a_score.total_cmp(&b_score).then(a_id.cmp(&b_id))
}

/// Merge replica views into one set of pools (see the module docs).
///
/// Counts and service add up across the views. Weights, groups, caps and
/// the pool size come from the first view that has them, so pass this
/// replica's own view first. Shares are recomputed over the merged active
/// set with [`pool_shares`]; group slot caps over the pool size, or less
/// when `ceiling` (the configured global ceiling) leaves less room than
/// that, as the scheduler computes them.
///
/// Each merged pool's `cap` is its configured size, the size every replica
/// enforces in shared mode, and `cluster_in_flight` is `None`. A group's, a
/// tenant's and a key's `served_tokens` (and so `share_score`) is the sum of
/// the scores each replica ranks it by, the same field a replica's own
/// snapshot gives.
pub fn merge_views(
    algorithm: FairshareAlgorithm,
    views: &[&ReplicaView],
    ceiling: usize,
) -> Vec<ModelPoolFairshare> {
    merge_ordered(algorithm, views, ceiling, &HashMap::new())
}

/// The tenants and keys of each pool in `views`, by [`PoolKey::slot_id`].
pub(crate) fn members(views: &[&ReplicaView]) -> BTreeMap<String, [Vec<Uuid>; 2]> {
    let mut all: BTreeMap<String, [BTreeSet<Uuid>; 2]> = BTreeMap::new();
    for p in views.iter().flat_map(|view| &view.pools) {
        let [tenants, keys] = all.entry(p.pool.clone()).or_default();
        tenants.extend(p.tenants.iter().map(|t| t.id));
        keys.extend(p.keys.iter().map(|k| k.id));
    }
    let lists = |of: [BTreeSet<Uuid>; 2]| of.map(|ids| ids.into_iter().collect());
    all.into_iter().map(|(p, of)| (p, lists(of))).collect()
}

/// [`merge_views`], with what the cluster's order knows of the pools it has
/// been asked for, in `usage`: their figures are the order's.
pub(crate) fn merge_ordered(
    algorithm: FairshareAlgorithm,
    views: &[&ReplicaView],
    ceiling: usize,
    usage: &HashMap<String, OrderUsage>,
) -> Vec<ModelPoolFairshare> {
    let mut order: Vec<String> = Vec::new();
    let mut pools: HashMap<String, PoolAcc> = HashMap::new();
    for view in views {
        for p in &view.pools {
            let acc = pools.entry(p.pool.clone()).or_insert_with(|| {
                order.push(p.pool.clone());
                PoolAcc::default()
            });
            acc.configured_cap.get_or_insert(p.configured_cap.max(1));
            acc.in_flight += p.in_flight;
            acc.slots += p.slots.max(p.in_flight);
            acc.queued += p.queued;
            if let Some(unlined) = &p.unlined {
                acc.add_unlined(unlined);
            }
            for g in &p.groups {
                let e = acc.groups.entry(g.name.clone()).or_default();
                e.weight.get_or_insert(g.weight.max(1));
                e.in_flight += g.in_flight;
                e.queued += g.queued;
                e.served += g.served;
            }
            for t in &p.tenants {
                let e = acc.tenants.entry(t.id).or_insert_with(|| TenantAcc {
                    group: t.group.clone(),
                    weight: t.weight.max(1),
                    cap: None,
                    in_flight: 0,
                    queued: 0,
                    served: 0.0,
                });
                if e.cap.is_none() {
                    e.cap = t.cap;
                }
                e.in_flight += t.in_flight;
                e.queued += t.queued;
                e.served += t.served;
            }
            for k in &p.keys {
                let e = acc.keys.entry(k.id).or_insert_with(|| KeyAcc {
                    tenant: k.tenant,
                    weight: k.weight.max(1),
                    cap: None,
                    in_flight: 0,
                    queued: 0,
                    served: 0.0,
                    end_user: k.end_user.clone(),
                });
                if e.cap.is_none() {
                    e.cap = k.cap;
                }
                e.in_flight += k.in_flight;
                e.queued += k.queued;
                e.served += k.served;
            }
        }
    }

    for (id, usage) in usage {
        if let Some(acc) = pools.get_mut(id) {
            acc.follow(algorithm, usage);
        }
    }
    let total_in_flight: usize = pools.values().map(|p| p.in_flight).sum();
    let headroom = ceiling.saturating_sub(total_in_flight);
    let mut out: Vec<ModelPoolFairshare> = order
        .into_iter()
        .filter_map(|id| {
            let acc = pools.remove(&id)?;
            Some(merge_pool(algorithm, &id, acc, headroom))
        })
        .collect();
    out.sort_by(|a, b| a.model.cmp(&b.model));
    out
}

fn merge_pool(
    algorithm: FairshareAlgorithm,
    id: &str,
    acc: PoolAcc,
    headroom: usize,
) -> ModelPoolFairshare {
    let model = match PoolKey::from_slot_id(id) {
        Some(key) => key.display_name().to_string(),
        None => id.to_string(),
    };
    let cap = acc.configured_cap.unwrap_or(1).max(1);
    let mut group_weights: HashMap<String, i64> = acc
        .groups
        .iter()
        .map(|(name, g)| {
            (
                name.clone(),
                g.weight.unwrap_or(crate::DEFAULT_GROUP_WEIGHT).max(1),
            )
        })
        .collect();
    for t in acc.tenants.values() {
        group_weights.entry(t.group.clone()).or_insert(100);
    }
    let share_tenants: Vec<ShareTenant<'_>> = acc
        .tenants
        .iter()
        .map(|(id, t)| ShareTenant {
            id: *id,
            group: &t.group,
            weight: t.weight,
            active: t.in_flight > 0 || t.queued > 0,
        })
        .collect();
    let share_keys: Vec<ShareKey> = acc
        .keys
        .iter()
        .map(|(id, k)| ShareKey {
            id: *id,
            tenant: k.tenant,
            weight: k.weight,
            active: k.in_flight > 0 || k.queued > 0,
        })
        .collect();
    let shares = pool_shares(algorithm, &group_weights, &share_tenants, &share_keys);

    // The same room the scheduler splits between groups: the pool, or less
    // when the global ceiling leaves less than that.
    let effective = cap.min(acc.slots.saturating_add(headroom)).max(1);
    let active_groups: Vec<(String, i64)> = shares
        .groups
        .keys()
        .map(|name| {
            let weight = group_weights
                .get(name)
                .copied()
                .unwrap_or(crate::DEFAULT_GROUP_WEIGHT);
            (name.clone(), weight)
        })
        .collect();
    let group_caps = group_slot_caps(effective, &active_groups);

    let mut groups: Vec<GroupFairshare> = acc
        .groups
        .iter()
        .map(|(name, g)| {
            let weight = g.weight.unwrap_or(crate::DEFAULT_GROUP_WEIGHT).max(1);
            let slot_cap = group_caps.get(name).copied().unwrap_or(0);
            GroupFairshare {
                name: name.clone(),
                weight,
                in_flight: g.in_flight,
                queued: g.queued,
                slot_cap,
                borrowed: g.in_flight.saturating_sub(slot_cap),
                served_tokens: g.served,
                share_score: g.served / weight as f64,
                weight_share: shares.group(name),
            }
        })
        .collect();
    groups.sort_by(|a, b| a.name.cmp(&b.name));

    let mut tenants: Vec<TenantFairshare> = acc
        .tenants
        .iter()
        .map(|(id, t)| TenantFairshare {
            tenant_id: *id,
            fairshare_group: t.group.clone(),
            weight: t.weight,
            max_in_flight: t.cap,
            in_flight: t.in_flight,
            queued: t.queued,
            served_tokens: t.served,
            share_score: t.served / t.weight as f64,
            weight_share: shares.tenant(id),
        })
        .collect();
    tenants.sort_by(|a, b| share_order(a.share_score, a.tenant_id, b.share_score, b.tenant_id));
    let mut keys: Vec<KeyFairshare> = acc
        .keys
        .iter()
        .map(|(id, k)| KeyFairshare {
            key_id: *id,
            tenant_id: k.tenant,
            weight: k.weight,
            max_in_flight: k.cap,
            in_flight: k.in_flight,
            queued: k.queued,
            served_tokens: k.served,
            share_score: k.served / k.weight as f64,
            weight_share: shares.key(id),
            end_user: k.end_user.clone(),
        })
        .collect();
    keys.sort_by(|a, b| share_order(a.share_score, a.key_id, b.share_score, b.key_id));

    ModelPoolFairshare {
        model,
        cap,
        configured_cap: cap,
        in_flight: acc.in_flight,
        slots: acc.slots,
        cluster_in_flight: None,
        queued: acc.queued,
        borrowed: groups.iter().map(|g| g.borrowed).sum(),
        held: 0,
        groups,
        tenants,
        keys,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tenant(id: Uuid, group: &str, in_flight: usize, queued: usize) -> ReplicaTenantView {
        ReplicaTenantView {
            id,
            group: group.into(),
            weight: 100,
            cap: None,
            in_flight,
            queued,
            served: in_flight as f64,
        }
    }

    fn key(id: Uuid, tenant: Uuid, in_flight: usize, queued: usize) -> ReplicaKeyView {
        ReplicaKeyView {
            id,
            tenant,
            weight: 100,
            cap: None,
            in_flight,
            queued,
            served: 0.0,
            end_user: None,
        }
    }

    fn group(name: &str, in_flight: usize, queued: usize) -> ReplicaGroupView {
        ReplicaGroupView {
            name: name.into(),
            weight: 100,
            in_flight,
            queued,
            served: in_flight as f64,
        }
    }

    /// One replica's view of a pool held by a single tenant on one key.
    fn single(
        pool: &str,
        cap: usize,
        t: Uuid,
        k: Uuid,
        in_flight: usize,
        queued: usize,
    ) -> ReplicaView {
        ReplicaView {
            order: None,
            version: VIEW_VERSION,
            pools: vec![ReplicaPoolView {
                pool: PoolKey::Model(pool.into()).slot_id(),
                configured_cap: cap,
                in_flight,
                queued,
                groups: vec![group("default", in_flight, queued)],
                tenants: vec![tenant(t, "default", in_flight, queued)],
                keys: vec![key(k, t, in_flight, queued)],
                ..Default::default()
            }],
        }
    }

    /// A tenant alone in a full 256-slot pool, spread over three replicas:
    /// merged, it holds every slot against a fair share of every slot, and
    /// every queued request is counted.
    #[test]
    fn a_single_tenant_full_pool_merges_to_the_whole_pool() {
        let (t, k) = (Uuid::new_v4(), Uuid::new_v4());
        let views = [
            single("m", 256, t, k, 42, 350),
            single("m", 256, t, k, 96, 209),
            single("m", 256, t, k, 118, 208),
        ];
        let refs: Vec<&ReplicaView> = views.iter().collect();
        let pools = merge_views(FairshareAlgorithm::Hierarchical, &refs, 4096);
        assert_eq!(pools.len(), 1);
        let p = &pools[0];
        assert_eq!(p.model, "m");
        assert_eq!((p.cap, p.configured_cap), (256, 256));
        assert_eq!((p.in_flight, p.queued), (256, 767));
        assert_eq!(p.cluster_in_flight, None);
        let tenant = &p.tenants[0];
        assert_eq!((tenant.in_flight, tenant.queued), (256, 767));
        assert!((tenant.weight_share - 1.0).abs() < 1e-12);
        let expected = tenant.weight_share * p.cap as f64;
        assert!(
            tenant.in_flight as f64 >= expected.floor(),
            "the tenant holds its whole fair share"
        );
        let g = &p.groups[0];
        assert_eq!(
            (g.in_flight, g.queued, g.slot_cap, g.borrowed),
            (256, 767, 256, 0)
        );
        assert!((g.weight_share - 1.0).abs() < 1e-12);
        let key = &p.keys[0];
        assert_eq!((key.in_flight, key.queued), (256, 767));
        assert!((key.weight_share - 1.0).abs() < 1e-12);
    }

    /// Shares are recomputed over the merged active set: a tenant active
    /// only on another replica still takes its share here.
    #[test]
    fn shares_follow_the_cluster_wide_active_set() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let (ka, kb) = (Uuid::new_v4(), Uuid::new_v4());
        let here = single("m", 10, a, ka, 10, 4);
        let there = single("m", 10, b, kb, 0, 3);
        let pools = merge_views(FairshareAlgorithm::Weighted, &[&here, &there], 4096);
        let p = &pools[0];
        assert_eq!((p.in_flight, p.queued), (10, 7));
        for t in &p.tenants {
            assert!((t.weight_share - 0.5).abs() < 1e-12, "{t:?}");
        }
        let b_row = p.tenants.iter().find(|t| t.tenant_id == b).unwrap();
        assert_eq!((b_row.in_flight, b_row.queued), (0, 3));
        // `a` holds 10 against a fair share of 5; `b` waits with none.
        let a_row = p.tenants.iter().find(|t| t.tenant_id == a).unwrap();
        assert_eq!(a_row.in_flight, 10);
    }

    /// Pools only another replica has are part of the merged view, sized
    /// from that replica's view.
    #[test]
    fn pools_from_every_replica_are_listed() {
        let (t, k) = (Uuid::new_v4(), Uuid::new_v4());
        let here = single("a", 8, t, k, 1, 0);
        let there = single("b", 16, t, k, 2, 1);
        let pools = merge_views(FairshareAlgorithm::Hierarchical, &[&here, &there], 4096);
        let names: Vec<(&str, usize)> = pools.iter().map(|p| (p.model.as_str(), p.cap)).collect();
        assert_eq!(names, vec![("a", 8), ("b", 16)]);
    }

    /// Hierarchical: a group's share splits by group weight first, then by
    /// tenant weight inside the group, over the merged active tenants.
    #[test]
    fn hierarchical_shares_split_by_group_then_tenant() {
        let (r1, r2, s) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let pool = PoolKey::Model("m".into()).slot_id();
        let view = |tenants: Vec<ReplicaTenantView>, groups: Vec<ReplicaGroupView>| ReplicaView {
            order: None,
            version: VIEW_VERSION,
            pools: vec![ReplicaPoolView {
                pool: pool.clone(),
                configured_cap: 12,
                in_flight: tenants.iter().map(|t| t.in_flight).sum(),
                queued: tenants.iter().map(|t| t.queued).sum(),
                groups,
                tenants,
                ..Default::default()
            }],
        };
        let mut research = group("research", 6, 0);
        research.weight = 200;
        let here = view(
            vec![tenant(r1, "research", 6, 0), tenant(s, "teaching", 2, 1)],
            vec![research.clone(), group("teaching", 2, 1)],
        );
        let there = view(
            vec![tenant(r2, "research", 4, 2)],
            vec![group("research", 4, 2)],
        );
        let pools = merge_views(FairshareAlgorithm::Hierarchical, &[&here, &there], 4096);
        let p = &pools[0];
        let share = |id: Uuid| {
            p.tenants
                .iter()
                .find(|t| t.tenant_id == id)
                .unwrap()
                .weight_share
        };
        // research weighs 200 (from the first view that names it), teaching 100.
        assert!((share(r1) - 1.0 / 3.0).abs() < 1e-12);
        assert!((share(r2) - 1.0 / 3.0).abs() < 1e-12);
        assert!((share(s) - 1.0 / 3.0).abs() < 1e-12);
        let g = |name: &str| p.groups.iter().find(|g| g.name == name).unwrap().clone();
        assert_eq!((g("research").in_flight, g("research").queued), (10, 2));
        assert_eq!(g("research").slot_cap, 8);
        assert_eq!(g("research").borrowed, 2);
        assert_eq!(g("teaching").slot_cap, 4);
    }

    /// The global ceiling bounds the room groups split, as on a replica.
    #[test]
    fn group_caps_follow_the_ceiling_when_it_binds() {
        let (t, k) = (Uuid::new_v4(), Uuid::new_v4());
        let here = single("m", 64, t, k, 6, 3);
        let pools = merge_views(FairshareAlgorithm::Hierarchical, &[&here], 8);
        assert_eq!(
            pools[0].groups[0].slot_cap, 8,
            "6 running + 2 left under the ceiling"
        );
    }

    #[test]
    fn keep_busiest_drops_the_quietest_and_counts_them() {
        let ids: Vec<Uuid> = (0..5).map(|_| Uuid::new_v4()).collect();
        let mut items: Vec<(Uuid, usize)> = ids.iter().copied().zip([3, 9, 1, 7, 5]).collect();
        let dropped = keep_busiest(&mut items, 3, |(id, n)| (*n, *id));
        assert_eq!(dropped, 2);
        assert_eq!(
            items.iter().map(|(_, n)| *n).collect::<Vec<_>>(),
            vec![9, 7, 5]
        );
    }

    /// The wire format round-trips and leaves out what is empty.
    #[test]
    fn views_round_trip_through_serde() {
        let (t, k) = (Uuid::new_v4(), Uuid::new_v4());
        let mut view = single("m", 8, t, k, 2, 1);
        view.pools[0].keys[0].end_user = Some(EndUser {
            parent_key: k,
            name: "someone".into(),
        });
        let json = serde_json::to_string(&view).unwrap();
        assert!(!json.contains("omitted"), "{json}");
        // Nor does it say anything of an order that is switched off.
        assert!(
            !json.contains("order") && !json.contains("unlined"),
            "{json}"
        );
        let back: ReplicaView = serde_json::from_str(&json).unwrap();
        assert_eq!(back, view);
    }

    /// Who is out of the order, and why, is known from the others' views: the
    /// gateway that left it says so to those that followed.
    #[test]
    fn why_there_is_no_one_order_is_read_from_the_views() {
        use FairshareAlgorithm::{Hierarchical, Weighted};
        let part = |algorithm, state| Some(OrderPart { algorithm, state });
        let in_it = part(Hierarchical, PartState::TakesPart);
        let state = |known: OrderState, parts: &[Option<OrderPart>]| {
            let peers = parts.iter().map(|order| PeerView {
                instance: "gw".into(),
                view: ReplicaView {
                    order: *order,
                    ..ReplicaView::default()
                },
                age_ms: 0,
            });
            let peers = PeerViews {
                live: parts.len() + 1,
                views: peers.collect(),
            };
            order_state(known, Hierarchical, &peers)
        };
        let starting = OrderState::Starting;
        assert_eq!(state(starting, &[]), starting);
        assert_eq!(state(starting, &[in_it, in_it]), starting);
        assert_eq!(state(starting, &[in_it, None]), OrderState::Waiting(1));
        let weighted = part(Weighted, PartState::TakesPart);
        assert_eq!(state(starting, &[weighted, None]), OrderState::Waiting(2));
        let overloaded = part(Hierarchical, PartState::Overloaded);
        let failing = part(Hierarchical, PartState::Failing);
        assert_eq!(
            state(starting, &[in_it, overloaded]),
            OrderState::Overloaded
        );
        assert_eq!(state(starting, &[failing, in_it]), OrderState::Failing);
        // What it knows by itself wins.
        for known in [OrderState::On, OrderState::Off, OrderState::Unavailable] {
            assert_eq!(state(known, &[overloaded, None]), known);
        }
    }

    /// What a view had beside the line stands in it soon after.
    #[test]
    fn nobody_is_counted_in_the_line_and_beside_it() {
        // Seven waited, three of them not lined up: still so, or lined up by
        // now, or most of them served since, or more have come.
        assert_eq!(waiting(4, 3, 7), 7);
        assert_eq!(waiting(7, 3, 7), 7);
        assert_eq!(waiting(1, 3, 7), 4);
        assert_eq!(waiting(9, 3, 7), 9);
        // The view is older than the line.
        assert_eq!(waiting(5, 0, 0), 5);
    }

    /// An order knows nothing of a tenant that has had requests running since
    /// before it began, and none waiting: it is shown with what its gateway
    /// says, at the clock.
    #[test]
    fn who_the_order_does_not_know_is_shown_too() {
        use crate::cluster::{GroupUsage, KeyUsage, OrderCounts, TenantUsage};
        let ids = [1, 2, 3, 4].map(Uuid::from_u128);
        let [known, unknown, key, other_key] = ids;
        let pool = |t, k, in_flight, queued| single("m", 8, t, k, in_flight, queued);
        let mut here = pool(known, key, 1, 7);
        let group = here.pools[0].groups[0].name.clone();
        here.pools[0].unlined = Some(Unlined {
            queued: 2,
            groups: BTreeMap::from([(group.clone(), 2)]),
            tenants: BTreeMap::from([(known, 2)]),
            keys: BTreeMap::from([(key, 2)]),
        });
        let there = pool(unknown, other_key, 2, 0);
        let usage = OrderUsage {
            ledger: 7,
            counts: OrderCounts {
                slots: 6,
                waiting: 5,
                ..OrderCounts::default()
            },
            requests: 6,
            group_clock: 1.0,
            groups: vec![GroupUsage {
                name: group,
                weight: 2,
                standing: 3.0,
                clock: 20.0,
                waiting: 5,
                running: 4,
            }],
            tenants: vec![TenantUsage {
                id: known,
                group: here.pools[0].tenants[0].group.clone(),
                weight: 4,
                standing: 30.0,
                key_clock: 0.0,
                waiting: 5,
                running: 4,
            }],
            keys: vec![KeyUsage {
                id: key,
                tenant: known,
                weight: 5,
                standing: 8.0,
                waiting: 5,
                running: 4,
            }],
            ..OrderUsage::default()
        };
        let algorithm = FairshareAlgorithm::Hierarchical;
        let id = here.pools[0].pool.clone();
        let usage = HashMap::from([(id, usage)]);
        let p = &merge_ordered(algorithm, &[&here, &there], 64, &usage)[0];
        assert_eq!((p.in_flight, p.slots, p.queued), (6, 6, 7));
        let g = &p.groups[0];
        assert_eq!((g.in_flight, g.queued, g.weight), (6, 7, 2));
        assert_eq!((g.share_score, g.served_tokens), (3.0, 6.0));
        let [first, second] = &p.tenants[..] else {
            panic!("{:?}", p.tenants);
        };
        assert_eq!((first.tenant_id, second.tenant_id), (unknown, known));
        assert_eq!((first.in_flight, first.queued), (2, 0));
        assert_eq!(first.share_score, 20.0);
        assert_eq!((second.in_flight, second.queued), (4, 7));
        assert_eq!((second.share_score, second.served_tokens), (30.0, 120.0));
        let mine = p.keys.iter().find(|k| k.key_id == key).unwrap();
        assert_eq!((mine.in_flight, mine.queued, mine.weight), (4, 7, 5));
    }
}
