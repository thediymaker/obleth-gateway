//! The order again, written to be read: no indexes, no counters, nothing
//! put off. Every total and level is worked out from the whole state when it
//! is needed, and whoever is held is raised at each move of a clock. The
//! indexed one has to agree with it after every call, to the last bit.

use super::*;

#[derive(Debug, Clone)]
struct NGroup {
    name: String,
    seq: u64,
    weight: i64,
    v: f64,
    clock: f64,
    /// What a slot stands for among its tenants, as of the last pick.
    slot_weight: f64,
}

#[derive(Debug, Clone)]
struct NTenant {
    id: Uuid,
    seq: u64,
    group: String,
    weight: i64,
    cap: usize,
    v: f64,
    key_clock: f64,
    running: usize,
    out: usize,
}

#[derive(Debug, Clone)]
struct NKey {
    id: Uuid,
    seq: u64,
    tenant: Uuid,
    weight: i64,
    cap: usize,
    v: f64,
    running: usize,
    out: usize,
    waiting: Vec<Place>,
}

#[derive(Clone)]
pub(super) struct Naive {
    algorithm: FairshareAlgorithm,
    divisor: usize,
    seq: u64,
    group_clock: f64,
    /// What a slot stands for among the groups, as of the last pick.
    group_slot_weight: f64,
    /// The weighted algorithm's one clock for tenants.
    clock: f64,
    groups: Vec<NGroup>,
    tenants: Vec<NTenant>,
    keys: Vec<NKey>,
    blocked: Vec<Uuid>,
}

/// One of those `slots` are split among: the slots it is sure of, its part
/// rounded up, and what a slot stands for.
#[derive(Clone, Copy)]
struct Part {
    sure: usize,
    at_most: usize,
    slot_weight: f64,
}

/// By weight, one slot at least, or nothing for anyone with fewer slots than
/// contenders.
fn split(slots: usize, weights: &[i64]) -> Vec<Part> {
    let none = Part {
        sure: 0,
        at_most: 0,
        slot_weight: 0.0,
    };
    if slots < weights.len() {
        return vec![none; weights.len()];
    }
    // Set aside whoever is due less than one of the slots left, until nobody
    // is. Each has one.
    let mut small = vec![false; weights.len()];
    let (left, total) = loop {
        let left = (slots - small.iter().filter(|s| **s).count()) as f64;
        let of = |i: usize| if small[i] { 0 } else { weights[i] };
        let total = (0..weights.len()).map(of).sum::<i64>() as f64;
        let due_less = |i: usize| left * (weights[i] as f64) < total;
        let more = (0..weights.len()).filter(|&i| !small[i] && due_less(i));
        let more: Vec<usize> = more.collect();
        if more.is_empty() {
            break (left, total);
        }
        for i in more {
            small[i] = true;
        }
    };
    let part = |i: usize| {
        let part = if small[i] {
            1.0
        } else {
            left * weights[i] as f64 / total
        };
        Part {
            sure: part.floor() as usize,
            at_most: part.ceil() as usize,
            slot_weight: total / left,
        }
    };
    (0..weights.len()).map(part).collect()
}

/// The weight a bill is divided by. `running` counts the request billed.
fn billed_weight(weight: i64, running: usize, slot_weight: f64) -> f64 {
    if running == 1 {
        slot_weight.max(weight as f64)
    } else {
        weight as f64
    }
}

fn lowest(standings: impl Iterator<Item = f64>) -> Option<f64> {
    standings.reduce(f64::min)
}

impl Naive {
    pub(super) fn new(algorithm: FairshareAlgorithm) -> Self {
        Naive {
            algorithm,
            divisor: 1,
            seq: 0,
            group_clock: 0.0,
            group_slot_weight: 0.0,
            clock: 0.0,
            groups: Vec::new(),
            tenants: Vec::new(),
            keys: Vec::new(),
            blocked: Vec::new(),
        }
    }

    fn turn(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    fn g(&mut self, name: &str) -> &mut NGroup {
        self.groups.iter_mut().find(|g| g.name == name).unwrap()
    }
    fn t(&mut self, id: Uuid) -> &mut NTenant {
        self.tenants.iter_mut().find(|t| t.id == id).unwrap()
    }
    fn k(&mut self, id: Uuid) -> &mut NKey {
        self.keys.iter_mut().find(|k| k.id == id).unwrap()
    }
    fn group_of(&self, tenant: Uuid) -> String {
        let t = self.tenants.iter().find(|t| t.id == tenant).unwrap();
        t.group.clone()
    }
    fn owner(&self, key: Uuid) -> Uuid {
        self.keys.iter().find(|k| k.id == key).unwrap().tenant
    }

    fn at_cap(&self, running: usize, cap: usize) -> bool {
        cap > 0 && running >= replica_share(cap, self.divisor)
    }

    // Who waits, who is held.

    fn keys_of(&self, tenant: Uuid) -> impl Iterator<Item = &NKey> {
        self.keys.iter().filter(move |k| k.tenant == tenant)
    }
    fn members(&self, group: &str) -> impl Iterator<Item = &NTenant> {
        let group = group.to_string();
        self.tenants.iter().filter(move |t| t.group == group)
    }
    fn waiting(&self, tenant: Uuid) -> usize {
        self.keys_of(tenant).map(|k| k.waiting.len()).sum()
    }
    fn group_waiting(&self, group: &str) -> usize {
        self.members(group).map(|t| self.waiting(t.id)).sum()
    }
    fn group_running(&self, group: &str) -> usize {
        self.members(group).map(|t| t.running).sum()
    }
    fn key_held(&self, k: &NKey) -> bool {
        self.blocked.contains(&k.id) || self.at_cap(k.running - k.out, k.cap)
    }
    fn tenant_held(&self, t: &NTenant) -> bool {
        self.blocked.contains(&t.id)
            || self.at_cap(t.running - t.out, t.cap)
            || self
                .keys_of(t.id)
                .filter(|k| !k.waiting.is_empty() || k.out > 0)
                .all(|k| self.key_held(k))
    }
    fn group_held(&self, group: &str) -> bool {
        self.members(group)
            .filter(|t| self.waiting(t.id) > 0)
            .all(|t| self.tenant_held(t))
    }

    // Levels.

    fn same_scope(&self, a: &str, b: &str) -> bool {
        self.algorithm == FairshareAlgorithm::Weighted || a == b
    }
    fn clock_of(&self, group: &str) -> f64 {
        match self.algorithm {
            FairshareAlgorithm::Weighted => self.clock,
            FairshareAlgorithm::Hierarchical => {
                self.groups.iter().find(|g| g.name == group).unwrap().clock
            }
        }
    }
    fn lowest_tenant(&self, group: &str) -> Option<f64> {
        lowest(
            self.tenants
                .iter()
                .filter(|t| self.same_scope(&t.group, group))
                .filter(|t| self.waiting(t.id) > 0 && !self.tenant_held(t))
                .map(|t| t.v),
        )
    }
    fn lowest_group(&self) -> Option<f64> {
        lowest(
            self.groups
                .iter()
                .filter(|g| self.group_waiting(&g.name) > 0 && !self.group_held(&g.name))
                .map(|g| g.v),
        )
    }
    fn lowest_key(&self, tenant: Uuid) -> Option<f64> {
        lowest(
            self.keys_of(tenant)
                .filter(|k| !k.waiting.is_empty() && !self.key_held(k))
                .map(|k| k.v),
        )
    }
    fn tenant_level(&self, group: &str) -> f64 {
        level(self.clock_of(group), self.lowest_tenant(group))
    }
    fn group_level(&self) -> f64 {
        level(self.group_clock, self.lowest_group())
    }
    fn key_level(&self, tenant: Uuid) -> f64 {
        let t = self.tenants.iter().find(|t| t.id == tenant).unwrap();
        level(t.key_clock, self.lowest_key(tenant))
    }

    // Calls.

    pub(super) fn meta(&mut self, m: &Member<'_>) -> Option<Uuid> {
        if let Some(g) = self.groups.iter_mut().find(|g| g.name == m.group) {
            g.weight = m.group_weight;
        } else {
            let v = self.group_level();
            let seq = self.turn();
            self.groups.push(NGroup {
                name: m.group.into(),
                seq,
                weight: m.group_weight,
                v,
                clock: 0.0,
                slot_weight: 0.0,
            });
        }
        if let Some(t) = self.tenants.iter_mut().find(|t| t.id == m.tenant) {
            t.weight = m.tenant_weight;
            t.cap = m.tenant_cap;
            if t.group != m.group {
                self.regroup(m.tenant, m.group);
            }
        } else {
            let v = self.tenant_level(m.group);
            let seq = self.turn();
            self.tenants.push(NTenant {
                id: m.tenant,
                seq,
                group: m.group.into(),
                weight: m.tenant_weight,
                cap: m.tenant_cap,
                v,
                key_clock: 0.0,
                running: 0,
                out: 0,
            });
        }
        let Some(k) = self.keys.iter_mut().find(|k| k.id == m.key) else {
            let v = self.key_level(m.tenant);
            let seq = self.turn();
            self.keys.push(NKey {
                id: m.key,
                seq,
                tenant: m.tenant,
                weight: m.key_weight,
                cap: m.key_cap,
                v,
                running: 0,
                out: 0,
                waiting: Vec::new(),
            });
            return None;
        };
        k.weight = m.key_weight;
        k.cap = m.key_cap;
        let from = k.tenant;
        if from == m.tenant {
            return None;
        }
        self.move_key(m.key, m.tenant);
        self.forget_tenant(from);
        Some(from)
    }

    fn regroup(&mut self, id: Uuid, to: &str) {
        let at = self.tenants.iter().position(|t| t.id == id).unwrap();
        let mut t = self.tenants.remove(at);
        let from = std::mem::replace(&mut t.group, to.to_string());
        let start = self.tenant_level(to);
        if self.waiting(id) > 0 && self.group_waiting(to) == 0 {
            let level = self.group_level();
            let g = self.g(to);
            g.v = g.v.max(level);
        }
        if self.algorithm == FairshareAlgorithm::Hierarchical {
            t.v = start;
            t.seq = self.turn();
        }
        self.tenants.push(t);
        self.forget_group(&from);
    }

    fn move_key(&mut self, key: Uuid, to: Uuid) {
        let group = self.group_of(to);
        let group_waited = self.group_waiting(&group) > 0;
        let at = self.keys.iter().position(|k| k.id == key).unwrap();
        let mut k = self.keys.remove(at);
        if !k.waiting.is_empty() && self.waiting(to) == 0 {
            let (tenants, groups) = (self.tenant_level(&group), self.group_level());
            if !group_waited {
                let g = self.g(&group);
                g.v = g.v.max(groups);
            }
            let t = self.t(to);
            t.v = t.v.max(tenants);
        }
        k.v = self.key_level(to);
        k.seq = self.turn();
        k.tenant = to;
        self.keys.push(k);
    }

    /// Raise whoever of the key's group, tenant and itself has nothing
    /// waiting (and, with `running`, nothing running) to where it starts.
    fn raise_absent(&mut self, tenant: Uuid, key: Uuid, running: bool) {
        let group = self.group_of(tenant);
        let (groups, tenants) = (self.group_level(), self.tenant_level(&group));
        let busy = |n: usize| running && n > 0;
        if self.group_waiting(&group) == 0 && !busy(self.group_running(&group)) {
            let g = self.g(&group);
            g.v = g.v.max(groups);
        }
        let waits = self.waiting(tenant) > 0;
        let t = self.t(tenant);
        if !waits && !busy(t.running) {
            t.v = t.v.max(tenants);
        }
        let keys = self.key_level(self.owner(key));
        let k = self.k(key);
        if k.waiting.is_empty() && !busy(k.running) {
            k.v = k.v.max(keys);
        }
    }

    pub(super) fn enqueue(&mut self, key: Uuid, place: Place) {
        self.raise_absent(self.owner(key), key, false);
        self.k(key).waiting.push(place);
    }

    pub(super) fn leave(&mut self, key: Uuid, place: Place) {
        let tenant = self.owner(key);
        self.k(key).waiting.retain(|p| *p != place);
        self.forget_key(key);
        self.forget_tenant(tenant);
    }

    pub(super) fn serve(&mut self, key: Uuid, place: Place, cost: f64, claim: bool) -> Charged {
        let tenant = self.owner(key);
        self.k(key).waiting.retain(|p| *p != place);
        self.occupy(tenant, key, claim);
        self.charge(tenant, key, cost, true)
    }

    pub(super) fn serve_now(&mut self, tenant: Uuid, key: Uuid, cost: f64) -> Charged {
        self.raise_absent(tenant, key, true);
        self.occupy(tenant, key, false);
        self.charge(tenant, key, cost, false)
    }

    pub(super) fn serve_held(
        &mut self,
        tenant: Uuid,
        key: Uuid,
        place: Option<Place>,
        cost: f64,
    ) -> Charged {
        if let Some(place) = place {
            self.k(key).waiting.retain(|p| *p != place);
        }
        self.charge(tenant, key, cost, false)
    }

    fn occupy(&mut self, tenant: Uuid, key: Uuid, claim: bool) {
        let t = self.t(tenant);
        t.running += 1;
        t.out += usize::from(claim);
        let k = self.k(key);
        k.running += 1;
        k.out += usize::from(claim);
    }

    fn vacate(&mut self, tenant: Uuid, key: Uuid, claim: bool) {
        let t = self.t(tenant);
        t.running -= 1;
        t.out -= usize::from(claim);
        let k = self.k(key);
        k.running -= 1;
        k.out -= usize::from(claim);
    }

    fn charge(&mut self, tenant: Uuid, key: Uuid, cost: f64, picked: bool) -> Charged {
        let (name, owner) = (self.group_of(tenant), self.owner(key));
        let (g, t, k) = (
            self.g(&name).clone(),
            self.t(tenant).clone(),
            self.k(key).clone(),
        );
        let weights = [
            billed_weight(g.weight, self.group_running(&name), self.group_slot_weight),
            billed_weight(t.weight, t.running, g.slot_weight),
            k.weight as f64,
        ];
        self.g(&name).v += cost / weights[0];
        self.t(tenant).v += cost / weights[1];
        self.k(key).v += cost / weights[2];

        // Nobody who waits stays further behind where this one began than
        // eight of its requests.
        if picked && self.algorithm == FairshareAlgorithm::Hierarchical {
            let names: Vec<String> = self.groups.iter().map(|g| g.name.clone()).collect();
            for other in names {
                if self.group_waiting(&other) > 0 {
                    let least = g.v - 8.0 * cost / weights[0];
                    self.g(&other).v = self.g(&other).v.max(least);
                }
            }
            let ids: Vec<Uuid> = self.members(&name).map(|t| t.id).collect();
            for other in ids {
                if self.waiting(other) > 0 {
                    let least = t.v - 8.0 * cost / weights[1];
                    self.t(other).v = self.t(other).v.max(least);
                }
            }
        }

        // Each clock moves to the lowest waiting one, or to where this one
        // began, and takes the held along.
        let moved = self.lowest_key(owner).unwrap_or(k.v);
        if moved > self.t(owner).key_clock {
            self.t(owner).key_clock = moved;
            let held: Vec<Uuid> = self
                .keys_of(owner)
                .filter(|k| !k.waiting.is_empty() && self.key_held(k))
                .map(|k| k.id)
                .collect();
            for id in held {
                self.k(id).v = self.k(id).v.max(moved);
            }
            let level = self.key_level(owner);
            let idle = |k: &NKey| k.tenant == owner && k.waiting.is_empty() && k.running == 0;
            self.keys.retain(|k| !idle(k) || k.v > level);
        }
        let moved = self.lowest_tenant(&name).unwrap_or(t.v);
        if moved > self.clock_of(&name) {
            match self.algorithm {
                FairshareAlgorithm::Weighted => self.clock = moved,
                FairshareAlgorithm::Hierarchical => self.g(&name).clock = moved,
            }
            let held: Vec<Uuid> = self
                .tenants
                .iter()
                .filter(|t| self.same_scope(&t.group, &name))
                .filter(|t| self.waiting(t.id) > 0 && self.tenant_held(t))
                .map(|t| t.id)
                .collect();
            for id in held {
                self.t(id).v = self.t(id).v.max(moved);
            }
        }
        let moved = self.lowest_group().unwrap_or(g.v);
        if moved > self.group_clock {
            self.group_clock = moved;
            let held: Vec<String> = self
                .groups
                .iter()
                .map(|g| g.name.clone())
                .filter(|g| self.group_waiting(g) > 0 && self.group_held(g))
                .collect();
            for name in held {
                self.g(&name).v = self.g(&name).v.max(moved);
            }
        }
        self.forget_groups();
        Charged {
            ledger: 7,
            group: (name.as_str().into(), g.seq),
            tenant: (tenant, t.seq),
            key: (key, k.seq),
            weights,
            cost,
        }
    }

    pub(super) fn release(&mut self, tenant: Uuid, key: Uuid) {
        self.vacate(tenant, key, false);
        let owner = self.owner(key);
        self.forget_key(key);
        self.forget_tenant(owner);
        self.forget_tenant(tenant);
    }

    pub(super) fn settle(&mut self, at: &Charged, delta: f64) {
        for g in &mut self.groups {
            if *g.name == *at.group.0 && g.seq == at.group.1 {
                g.v += delta / at.weights[0];
            }
        }
        for t in &mut self.tenants {
            if (t.id, t.seq) == at.tenant {
                t.v += delta / at.weights[1];
            }
        }
        for k in &mut self.keys {
            if (k.id, k.seq) == at.key {
                k.v += delta / at.weights[2];
            }
        }
    }

    pub(super) fn confirm(&mut self, tenant: Uuid, key: Uuid) {
        self.t(tenant).out -= 1;
        self.k(key).out -= 1;
    }

    pub(super) fn refuse(&mut self, at: &Charged, place: Place, claim: bool) {
        let (tenant, key) = (at.tenant.0, at.key.0);
        self.vacate(tenant, key, claim);
        self.settle(at, -at.cost);
        // Who was billed has been waiting all along. The others take the
        // request in as they would an arrival.
        let owner = self.owner(key);
        let group = self.group_of(owner);
        let (groups, tenants) = (self.group_level(), self.tenant_level(&group));
        let keys = self.key_level(owner);
        if self.group_waiting(&group) == 0 {
            let g = self.g(&group);
            if (&*g.name, g.seq) != (&*at.group.0, at.group.1) {
                g.v = g.v.max(groups);
            }
        }
        if self.waiting(owner) == 0 {
            let t = self.t(owner);
            if (t.id, t.seq) != at.tenant {
                t.v = t.v.max(tenants);
            }
        }
        let k = self.k(key);
        if k.waiting.is_empty() && k.seq != at.key.1 {
            k.v = k.v.max(keys);
        }
        k.waiting.push(place);
        self.forget_tenant(tenant);
    }

    pub(super) fn block(&mut self, id: Uuid) {
        self.blocked.push(id);
    }
    pub(super) fn unblock(&mut self) {
        self.blocked.clear();
    }
    pub(super) fn set_divisor(&mut self, divisor: usize) {
        self.divisor = divisor;
    }

    // Forgetting.

    fn forget_key(&mut self, key: Uuid) {
        let level = self.key_level(self.owner(key));
        self.keys
            .retain(|k| k.id != key || !k.waiting.is_empty() || k.running > 0 || k.v > level);
    }

    fn tenant_quiet(&self, t: &NTenant) -> bool {
        t.running == 0
            && self
                .keys_of(t.id)
                .all(|k| k.waiting.is_empty() && k.running == 0)
    }

    fn drop_tenant(&mut self, id: Uuid) {
        self.keys.retain(|k| k.tenant != id);
        let group = self.group_of(id);
        self.tenants.retain(|t| t.id != id);
        self.forget_group(&group);
    }

    fn forget_tenant(&mut self, id: Uuid) {
        let Some(t) = self.tenants.iter().find(|t| t.id == id) else {
            return;
        };
        let alone = !self
            .tenants
            .iter()
            .any(|o| o.id != id && self.same_scope(&o.group, &t.group));
        if self.tenant_quiet(t) && (alone || t.v <= self.tenant_level(&t.group)) {
            self.drop_tenant(id);
        }
    }

    fn forget_reached_tenants(&mut self, group: &str) {
        let level = self.tenant_level(group);
        let mut reached: Vec<Uuid> = self
            .tenants
            .iter()
            .filter(|t| self.same_scope(&t.group, group) && self.tenant_quiet(t) && t.v <= level)
            .map(|t| t.id)
            .collect();
        reached.sort();
        for id in reached {
            self.drop_tenant(id);
        }
    }

    pub(super) fn forget_quiet_tenants(&mut self) {
        let mut groups: Vec<String> = self.groups.iter().map(|g| g.name.clone()).collect();
        groups.sort();
        for group in groups {
            if self.groups.iter().any(|g| g.name == group) {
                self.forget_reached_tenants(&group);
            }
        }
        let ids: Vec<Uuid> = self.tenants.iter().map(|t| t.id).collect();
        for id in ids {
            self.forget_tenant(id);
        }
        self.forget_groups();
    }

    fn forget_group(&mut self, group: &str) {
        let level = self.group_level();
        let empty = self.members(group).next().is_none();
        self.groups
            .retain(|g| g.name != group || !empty || g.v > level);
    }

    fn forget_groups(&mut self) {
        let names: Vec<String> = self.groups.iter().map(|g| g.name.clone()).collect();
        for name in names {
            self.forget_group(&name);
        }
    }

    // Who goes next.

    fn key_can(&self, k: &NKey) -> bool {
        !k.waiting.is_empty() && !self.blocked.contains(&k.id) && !self.at_cap(k.running, k.cap)
    }

    fn tenant_can(&self, t: &NTenant) -> bool {
        !self.blocked.contains(&t.id)
            && !self.at_cap(t.running, t.cap)
            && self.keys_of(t.id).any(|k| self.key_can(k))
    }

    pub(super) fn pick(&mut self, effective: usize) -> Option<(Uuid, Uuid)> {
        let effective = effective.max(1);
        let mut line: Vec<&NTenant> = self.tenants.iter().collect();
        line.sort_by_key(|t| (Standing(t.v), t.seq));
        let first = |of: &dyn Fn(&NTenant) -> bool| {
            line.iter().copied().find(|t| self.tenant_can(t) && of(t))
        };
        let mut slot_weights = None;
        let tenant = match self.algorithm {
            FairshareAlgorithm::Weighted => first(&|_| true)?,
            FairshareAlgorithm::Hierarchical => {
                let active = |t: &&NTenant| t.running > 0 || self.waiting(t.id) > 0;
                let mut groups: Vec<&NGroup> = self
                    .groups
                    .iter()
                    .filter(|g| self.members(&g.name).any(|t| active(&t)))
                    .collect();
                groups.sort_by_key(|g| (Standing(g.v), g.seq));
                let weights: Vec<i64> = groups.iter().map(|g| g.weight).collect();
                let parts = split(effective, &weights);
                // First whoever is below the slots it is sure of, then
                // whoever is below its part rounded up, then anyone.
                let can = |g: &NGroup| first(&|t| t.group == g.name).is_some();
                let running = |i: usize| self.group_running(&groups[i].name);
                let find = |of: &dyn Fn(usize) -> bool| {
                    (0..groups.len()).find(|&i| can(groups[i]) && of(i))
                };
                let i = find(&|i| running(i) < parts[i].sure)
                    .or_else(|| find(&|i| running(i) < parts[i].at_most))
                    .or_else(|| find(&|_| true))?;
                // The same among its tenants, for the slots the group is sure
                // of.
                let (name, sure) = (&groups[i].name, parts[i].sure);
                let members: Vec<&NTenant> = line
                    .iter()
                    .copied()
                    .filter(|t| t.group == *name)
                    .filter(active)
                    .collect();
                let weights: Vec<i64> = members.iter().map(|t| t.weight).collect();
                let split = split(sure, &weights);
                let find = |of: &dyn Fn(usize) -> bool| {
                    (0..members.len()).find(|&j| self.tenant_can(members[j]) && of(j))
                };
                let j = find(&|j| members[j].running < split[j].sure)
                    .or_else(|| {
                        find(&|j| running(i) < sure && members[j].running < split[j].at_most)
                    })
                    .or_else(|| find(&|_| true))?;
                slot_weights = Some((name.clone(), parts[i].slot_weight, split[j].slot_weight));
                members[j]
            }
        };
        let key = self
            .keys_of(tenant.id)
            .filter(|k| self.key_can(k))
            .min_by_key(|k| (Standing(k.v), k.waiting.iter().min().copied(), k.id))?;
        let next = (tenant.id, key.id);
        if let Some((group, among_groups, among_tenants)) = slot_weights {
            self.group_slot_weight = among_groups;
            self.g(&group).slot_weight = among_tenants;
        }
        Some(next)
    }

    /// Everything there is to know, in one order.
    pub(super) fn state(&self) -> Vec<String> {
        let mut state = vec![format!("group clock {:x}", self.group_clock.to_bits())];
        if self.algorithm == FairshareAlgorithm::Weighted {
            state.push(format!("clock {:x}", self.clock.to_bits()));
        }
        state.extend(self.groups.iter().map(|g| {
            let n = (self.group_waiting(&g.name), self.group_running(&g.name));
            say_group(&g.name, g.seq, g.v, g.clock, n)
        }));
        state.extend(self.tenants.iter().map(|t| {
            let n = (self.waiting(t.id), t.running);
            say_tenant(t.id, t.seq, &t.group, t.v, t.key_clock, n)
        }));
        state.extend(self.keys.iter().map(|k| {
            let n = (k.waiting.len(), k.running);
            say_key(k.id, k.seq, k.tenant, k.v, n)
        }));
        state.sort();
        state
    }
}
