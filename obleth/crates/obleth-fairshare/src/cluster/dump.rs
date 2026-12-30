//! Everything a [`ClusterOrder`] holds, as text: what the tests of the Redis
//! scripts compare with what those left in Redis.

use std::collections::BTreeSet;

use super::ClusterOrder;
use crate::order::Seat;

/// A double by its bits.
fn bits(x: f64) -> String {
    format!("{:016x}", (x + 0.0).to_bits())
}

/// Names as they are: a script that is to print the same cannot escape them.
fn listed(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|name| format!("\"{name}\"")).collect();
    format!("[{}]", quoted.join(", "))
}

impl ClusterOrder {
    /// One line for each thing it knows, sorted. Not part of the interface.
    #[doc(hidden)]
    pub fn dump(&self, now: u64) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut say = |line: String| {
            out.insert(line);
        };
        for (field, n) in &self.counts.totals {
            say(format!("total {field} {n}"));
        }
        for field in &self.outside {
            say(format!("outside {field}"));
        }
        for (owner, fields) in &self.counts.held {
            let hold = owner.strip_prefix("hold:");
            for (field, n) in fields {
                match hold {
                    Some(id) => say(format!("held-by-hold {id} {field} {n}")),
                    None => say(format!("held {owner} {field} {n}")),
                }
                if let (Some(id), Some(pool)) = (hold, field.strip_prefix("h|")) {
                    if let Some(until) = self.holds.get(id) {
                        say(format!("listed {pool} {id} {until}"));
                    }
                }
            }
        }
        for (gateway, until) in &self.replicas {
            say(format!("replica {gateway} {until}"));
        }
        for (gateway, (algorithm, until)) in &self.ordering {
            if *until > now {
                say(format!("ordering {gateway} {algorithm:?} {until}"));
            }
        }
        for (id, until) in &self.holds {
            say(format!("hold {id} {until}"));
        }
        for (id, t) in &self.hold_tickets {
            say(format!("ticket {id} {}|{}|{}", t.line, t.id, t.gateway));
        }
        for (id, at) in &self.recent {
            say(format!("recent {id} {at}"));
        }
        for (id, n) in &self.chain {
            say(format!("chain {id} {n}"));
        }
        for (pool, until) in &self.starving {
            say(format!("starving {pool} {until}"));
        }
        for (pool, p) in &self.prices {
            let [a, b, c, d] = [p.cost, p.slot_ms, p.hold_ms, p.holds].map(bits);
            say(format!("price {pool} {a} {b} {c} {d} {}", p.at));
        }
        let behind = self.behind_others.iter();
        let behind = behind.map(|(pool, below)| format!("{pool}<{below}"));
        say(format!(
            "shared turns={} ledger={} mixed={} due={} interactive={} background={} behind={} \
             beat={} voided={} aside={}",
            self.turns,
            self.last_ledger,
            self.mixed,
            listed(&self.due),
            listed(&self.at_ceiling[0]),
            listed(&self.at_ceiling[1]),
            listed(&behind.collect::<Vec<_>>()),
            self.beat_at,
            self.voided
                .iter()
                .map(|(gateway, line)| format!("{gateway}|{line},"))
                .collect::<String>(),
            self.aside
                .iter()
                .map(|(name, until)| format!("{name}:{until},"))
                .collect::<String>(),
        ));
        if self.claims_wait > now {
            say(format!("claims wait={}", self.claims_wait));
        }
        if self.claims_passed > 0 {
            say(format!("claims passed={}", self.claims_passed));
        }
        for (gateway, l) in &self.lines {
            say(format!(
                "line {gateway} epoch={} line={} seen={} strikes={} struck={} until={}",
                l.epoch, l.line, l.seen, l.strikes, l.struck, l.until
            ));
        }
        for ((gateway, line), waits) in &self.waits {
            for (id, w) in waits {
                say(format!(
                    "waits {gateway}|{line} {id} {} {} {} {} {} {} {}",
                    w.pool,
                    w.key,
                    w.place.arrival,
                    w.place.id,
                    bits(w.cost),
                    w.slots,
                    w.hold.as_deref().unwrap_or("")
                ));
            }
        }
        for (gateway, offers) in &self.offers {
            for (id, o) in offers {
                let (g, at) = (&o.grant, &o.grant.charged);
                let [a, b, c] = at.weights.map(bits);
                say(format!(
                    "offer {gateway} {id} {} {} {} {} {} {} {} {} {} {} {a} {b} {c} {}",
                    o.turn,
                    g.pool,
                    g.slots,
                    at.ledger,
                    at.group.0,
                    at.group.1,
                    at.tenant.0,
                    at.tenant.1,
                    at.key.0,
                    at.key.1,
                    bits(at.cost)
                ));
            }
        }
        for (pool, p) in &self.pools {
            let (c, order) = (&p.config, &p.order);
            let [clocks_g, clock] = order.clocks().map(bits);
            say(format!(
                "pool {pool} ledger={} seq={} arrivals={} seeded={} clocks={clocks_g},{clock} \
                 slot={} waiting={} keys={} limits={},{},{},{},{}",
                order.ledger(),
                order.seq,
                p.arrivals,
                p.seeded,
                bits(order.group_slot_weight),
                order.waiting(),
                order.waiting_keys(),
                c.cap,
                c.model_cap,
                c.floor,
                c.global_cap,
                c.global_share
            ));
            for (name, g) in &order.groups {
                let [v, clock] = order.group_at(g).map(bits);
                say(format!(
                    "group {pool} {name} {} {} {v} {clock} {} {} {} {}",
                    g.seq,
                    g.weight,
                    bits(g.scope.slot_weight),
                    g.waiting,
                    g.running,
                    g.tenants
                ));
            }
            for (id, t) in order.tenants.iter().chain(&order.quiet) {
                say(format!(
                    "tenant {pool} {id} {} {} {} {} {} {} {} {} {} {} {}",
                    t.seq,
                    t.group,
                    t.weight,
                    t.cap,
                    bits(order.tenant_at(t)),
                    bits(t.key_clock),
                    t.waiting,
                    t.running,
                    t.keys,
                    t.idle.len(),
                    order.quiet.contains_key(id)
                ));
            }
            for (id, k) in &order.keys {
                let seat = match k.seat {
                    Seat::Out => "out".to_string(),
                    Seat::Held => "held".to_string(),
                    Seat::Idle => "idle".to_string(),
                    Seat::Ready(head) => format!("ready:{},{}", head.arrival, head.id),
                };
                say(format!(
                    "key {pool} {id} {} {} {} {} {} {} {} {seat}",
                    k.seq,
                    k.tenant,
                    k.weight,
                    k.cap,
                    bits(order.key_at(k)),
                    k.waiting(),
                    k.running
                ));
            }
        }
        out
    }
}
