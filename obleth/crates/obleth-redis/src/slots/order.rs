//! The cluster-wide order in Redis: one method per script, with the
//! arguments and answers of [`obleth_fairshare::ClusterOrder`], which says
//! what each does (see also the notes above `scripts::ORDER_ARRIVE`).

use std::time::Duration;

use obleth_config::FairshareAlgorithm;
use obleth_fairshare::cluster::{
    GroupUsage, KeyUsage, OrderAnswer, OrderCaller, OrderConfig, OrderCounts, OrderEnd,
    OrderExchange, OrderGrant, OrderLive, OrderRefusal, OrderRelease, OrderReply, OrderTally,
    OrderUsage, OrderWaiter, TenantUsage,
};
use obleth_fairshare::{Charged, OrderSeed, PoolHoldings};
use redis::{FromRedisValue, ScriptInvocation, Value};
use uuid::Uuid;

use super::{holding_fields, SlotKeys};
use crate::{RedisError, RedisStore};

fn letter(algorithm: FairshareAlgorithm) -> &'static str {
    match algorithm {
        FairshareAlgorithm::Hierarchical => "h",
        FairshareAlgorithm::Weighted => "w",
    }
}

/// What every order script gets (see `scripts/order_store.lua`).
fn call<'a>(
    script: &'a redis::Script,
    keys: &SlotKeys,
    algorithm: FairshareAlgorithm,
    gateway: &str,
    epoch: u64,
) -> ScriptInvocation<'a> {
    let mut call = script.prepare_invoke();
    call.key(&keys.replicas)
        .key(&keys.ordering)
        .key(&keys.totals)
        .key(&keys.holds)
        .key(&keys.recent)
        .key(&keys.chain)
        .key(&keys.lines)
        .arg(&keys.order_prefix)
        .arg(&keys.held_prefix)
        .arg(&keys.hold_prefix)
        .arg(&keys.test_clock)
        .arg(letter(algorithm))
        .arg(gateway)
        .arg(epoch)
        .arg(&keys.channel);
    call
}

fn add_config(call: &mut ScriptInvocation<'_>, c: &OrderConfig) {
    call.arg(c.cap)
        .arg(c.model_cap)
        .arg(c.floor)
        .arg(c.global_cap)
        .arg(c.global_share);
}

/// As `O.read_arrived` of the scripts reads them.
fn add_arrivals(
    c: &mut ScriptInvocation<'_>,
    pool: &str,
    config: &OrderConfig,
    waiters: &[OrderWaiter],
) {
    c.arg(pool);
    add_config(c, config);
    c.arg(waiters.len());
    for w in waiters {
        c.arg(w.id)
            .arg(w.line)
            .arg(w.age_ms)
            .arg(w.cost)
            .arg(w.slots)
            .arg(&w.group)
            .arg(w.group_weight)
            .arg(w.tenant.to_string())
            .arg(w.tenant_weight)
            .arg(w.tenant_cap)
            .arg(w.key.to_string())
            .arg(w.key_weight)
            .arg(w.key_cap)
            .arg(w.hold.as_deref().unwrap_or(""));
    }
}

/// As `O.read_ended` of the scripts reads it.
fn add_ended(c: &mut ScriptInvocation<'_>, r: &OrderRelease) {
    let at = &r.charged;
    c.arg(&r.pool)
        .arg(r.tenant.to_string())
        .arg(r.key.to_string())
        .arg(r.slots)
        .arg(at.ledger)
        .arg(&*at.group.0)
        .arg(at.group.1)
        .arg(at.tenant.0.to_string())
        .arg(at.tenant.1)
        .arg(at.key.0.to_string())
        .arg(at.key.1)
        .arg(&at.weights[..])
        .arg(at.cost);
    let (how, held_ms, cost) = match r.end {
        OrderEnd::Settle { held_ms, cost } => ("s", held_ms, cost),
        OrderEnd::Pardon { held_ms } => ("p", held_ms, 0.0),
        OrderEnd::Undo => ("u", 0.0, 0.0),
    };
    c.arg(how).arg(held_ms).arg(cost);
    match &r.hold {
        Some(hold) => c
            .arg(&hold.id)
            .arg(hold.ttl.as_millis().max(1) as u64)
            .arg(hold.remember.as_millis().max(1) as u64)
            .arg(hold.arrived_ago.as_millis() as u64)
            .arg(hold.max_held)
            .arg(hold.max_run),
        None => c.arg("").arg(&[1, 1, 0, 0, 1][..]),
    };
}

/// A flat reply, read from the front.
struct Row(std::vec::IntoIter<Value>);

impl Row {
    fn of(reply: Value) -> crate::Result<Self> {
        match reply {
            Value::Array(items) => Ok(Row(items.into_iter())),
            _ => Err(unexpected()),
        }
    }

    fn next<T: FromRedisValue>(&mut self) -> crate::Result<T> {
        let item = self.0.next().ok_or_else(unexpected)?;
        Ok(redis::from_redis_value(&item)?)
    }

    /// Whole µs, the last thing in a reply.
    fn script_us(&mut self) -> crate::Result<u64> {
        self.next()
    }

    fn tally(&mut self) -> crate::Result<OrderTally> {
        Ok(OrderTally {
            taken: self.next()?,
            lapsed: self.next()?,
            refunded: self.next()?,
            voided: self.next()?,
        })
    }

    fn id(&mut self) -> crate::Result<Uuid> {
        Uuid::parse_str(&self.next::<String>()?).map_err(|_| unexpected())
    }

    /// A list, after its length.
    fn list<T>(
        &mut self,
        mut item: impl FnMut(&mut Self) -> crate::Result<T>,
    ) -> crate::Result<Vec<T>> {
        (0..self.next::<usize>()?).map(|_| item(self)).collect()
    }
}

fn unexpected() -> RedisError {
    let text = "unexpected reply to a script of the order";
    RedisError::Redis((redis::ErrorKind::TypeError, text).into())
}

fn parse_answer(reply: Value, seeds: bool) -> crate::Result<OrderAnswer> {
    let mut row = Row::of(reply)?;
    match row.next::<i64>()? {
        1 => {}
        -4 => return Ok(Err(OrderRefusal::NotLive)),
        -2 => return Ok(Err(OrderRefusal::OldGateway)),
        -5 => return Ok(Err(OrderRefusal::StartOver)),
        _ => return Err(unexpected()),
    }
    let mut reply = OrderReply {
        line: row.next()?,
        mute_ms: row.next()?,
        more: row.next::<i64>()? == 1,
        now: row.next()?,
        turn: row.next()?,
        global: row.next()?,
        ..OrderReply::default()
    };
    let seeded = (row.next()?, row.next::<i64>()? == 1);
    reply.seeded = seeds.then_some(seeded);
    reply.grants = row.list(|row| {
        let (id, pool, tenant, key) = (row.next()?, row.next()?, row.id()?, row.id()?);
        let (slots, ledger) = (row.next()?, row.next()?);
        let group = row.next::<String>()?;
        let charged = Charged {
            ledger,
            group: (group.as_str().into(), row.next()?),
            tenant: (tenant, row.next()?),
            key: (key, row.next()?),
            weights: [row.next()?, row.next()?, row.next()?],
            cost: row.next()?,
        };
        Ok(OrderGrant {
            id,
            pool,
            tenant,
            key,
            slots,
            charged,
        })
    })?;
    reply.pools = row.list(|row| {
        Ok(OrderCounts {
            pool: row.next()?,
            slots: row.next()?,
            waiting: row.next()?,
            waiting_keys: row.next()?,
            hold_ms: row.next()?,
            holds: row.next()?,
        })
    })?;
    reply.aside = row.list(|row| Ok((row.next()?, row.next()?)))?;
    reply.tally = row.tally()?;
    reply.script_us = row.script_us()?;
    Ok(Ok(reply))
}

fn parse_usage(pool: &str, reply: Value) -> crate::Result<OrderUsage> {
    let mut row = Row::of(reply)?;
    let (now, ledger) = (row.next()?, row.next()?);
    let (group_clock, clock) = (row.next()?, row.next()?);
    let rate = [row.next()?, row.next()?];
    let (slots, requests) = (row.next()?, row.next()?);
    Ok(OrderUsage {
        now,
        ledger,
        group_clock,
        clock,
        rate,
        requests,
        counts: OrderCounts {
            pool: pool.to_string(),
            slots,
            waiting: row.next()?,
            waiting_keys: row.next()?,
            hold_ms: row.next()?,
            holds: row.next()?,
        },
        groups: row.list(|row| {
            Ok(GroupUsage {
                name: row.next()?,
                weight: row.next()?,
                standing: row.next()?,
                clock: row.next()?,
                waiting: row.next()?,
                running: row.next()?,
            })
        })?,
        tenants: row.list(|row| {
            Ok(TenantUsage {
                id: row.id()?,
                group: row.next()?,
                weight: row.next()?,
                standing: row.next()?,
                key_clock: row.next()?,
                waiting: row.next()?,
                running: row.next()?,
            })
        })?,
        keys: row.list(|row| {
            Ok(KeyUsage {
                id: row.id()?,
                tenant: row.id()?,
                weight: row.next()?,
                standing: row.next()?,
                waiting: row.next()?,
                running: row.next()?,
            })
        })?,
    })
}

impl RedisStore {
    async fn order_answer(
        &self,
        call: ScriptInvocation<'_>,
        seeds: bool,
    ) -> crate::Result<OrderAnswer> {
        let mut conn = self.conn.clone();
        parse_answer(call.invoke_async(&mut conn).await?, seeds)
    }

    /// Requests of one pool join the line, or are served at once: at most
    /// [`ORDER_BATCH`](crate::ORDER_BATCH) in one call.
    pub async fn slot_order_arrive(
        &self,
        keys: &SlotKeys,
        by: &OrderCaller,
        pool: &str,
        config: &OrderConfig,
        waiters: &[OrderWaiter],
    ) -> crate::Result<OrderAnswer> {
        let script = crate::order_arrive_script();
        let mut c = call(script, keys, by.algorithm, &by.gateway, by.epoch);
        add_arrivals(&mut c, pool, config, waiters);
        self.order_answer(c, false).await
    }

    /// A request ended, or a grant found nobody.
    pub async fn slot_order_release(
        &self,
        keys: &SlotKeys,
        by: &OrderCaller,
        r: &OrderRelease,
    ) -> crate::Result<OrderAnswer> {
        let script = crate::order_release_script();
        let mut c = call(script, keys, by.algorithm, &by.gateway, by.epoch);
        add_ended(&mut c, r);
        self.order_answer(c, false).await
    }

    /// The callers of the waiting requests `ids` have gone: at most
    /// [`ORDER_BATCH`](crate::ORDER_BATCH) in one call.
    pub async fn slot_order_leave(
        &self,
        keys: &SlotKeys,
        by: &OrderCaller,
        ids: &[u64],
    ) -> crate::Result<OrderAnswer> {
        let script = crate::order_leave_script();
        let mut c = call(script, keys, by.algorithm, &by.gateway, by.epoch);
        c.arg(ids.len()).arg(ids);
        self.order_answer(c, false).await
    }

    /// All a gateway has to say: at most
    /// [`ORDER_BATCH`](crate::ORDER_BATCH) of each kind in one call, and
    /// better fewer together.
    pub async fn slot_order_exchange(
        &self,
        keys: &SlotKeys,
        by: &OrderCaller,
        all: &OrderExchange,
    ) -> crate::Result<OrderAnswer> {
        let script = crate::order_exchange_script();
        let mut c = call(script, keys, by.algorithm, &by.gateway, by.epoch);
        c.arg(all.ended.len());
        for r in &all.ended {
            add_ended(&mut c, r);
        }
        c.arg(all.gone.len()).arg(&all.gone[..]);
        c.arg(all.arrived.len());
        for a in &all.arrived {
            add_arrivals(&mut c, &a.pool, &a.config, &a.waiters);
        }
        self.order_answer(c, false).await
    }

    /// Collect what is on offer. Models are set aside by their
    /// [`aside_name`](obleth_fairshare::cluster::aside_name).
    pub async fn slot_order_poll(
        &self,
        keys: &SlotKeys,
        by: &OrderCaller,
        configs: &[(String, OrderConfig)],
        starving: &[String],
        starving_for: Duration,
        aside: &[(String, Duration)],
    ) -> crate::Result<OrderAnswer> {
        let script = crate::order_poll_script();
        let mut c = call(script, keys, by.algorithm, &by.gateway, by.epoch);
        c.arg(configs.len());
        for (pool, config) in configs {
            c.arg(pool);
            add_config(&mut c, config);
        }
        c.arg(starving.len()).arg(starving);
        c.arg(starving_for.as_millis() as u64);
        c.arg(aside.len());
        for (name, long) in aside {
            c.arg(name).arg(long.as_millis() as u64);
        }
        self.order_answer(c, false).await
    }

    /// Start over under a higher epoch, holding exactly `holdings`.
    pub async fn slot_order_reconcile(
        &self,
        keys: &SlotKeys,
        by: &OrderCaller,
        holdings: &[PoolHoldings],
        sole: bool,
    ) -> crate::Result<OrderAnswer> {
        let script = crate::order_reconcile_script();
        let mut c = call(script, keys, by.algorithm, &by.gateway, by.epoch);
        let fields = holding_fields(holdings);
        c.arg(u8::from(sole)).arg(fields.len());
        for (field, n) in fields {
            c.arg(field).arg(n);
        }
        self.order_answer(c, false).await
    }

    /// Start a pool's ledger from what one gateway knew.
    pub async fn slot_order_seed(
        &self,
        keys: &SlotKeys,
        by: &OrderCaller,
        pool: &str,
        config: &OrderConfig,
        seed: &OrderSeed,
    ) -> crate::Result<OrderAnswer> {
        let script = crate::order_seed_script();
        let mut c = call(script, keys, by.algorithm, &by.gateway, by.epoch);
        c.arg(pool);
        add_config(&mut c, config);
        c.arg(seed.groups.len());
        for g in &seed.groups {
            c.arg(&g.name).arg(g.weight).arg(g.lead);
        }
        c.arg(seed.tenants.len());
        for t in &seed.tenants {
            c.arg(t.id.to_string())
                .arg(&t.group)
                .arg(t.weight)
                .arg(t.cap)
                .arg(t.lead);
        }
        c.arg(seed.keys.len());
        for k in &seed.keys {
            c.arg(k.id.to_string())
                .arg(k.tenant.to_string())
                .arg(k.weight)
                .arg(k.cap)
                .arg(k.lead);
        }
        self.order_answer(c, true).await
    }

    /// What the pool's order knows of these tenants, their groups and these
    /// keys: a thousand together at most, since Redis does nothing else
    /// meanwhile.
    pub async fn slot_order_usage(
        &self,
        keys: &SlotKeys,
        algorithm: FairshareAlgorithm,
        pool: &str,
        tenants: &[Uuid],
        of_keys: &[Uuid],
    ) -> crate::Result<OrderUsage> {
        let script = crate::order_usage_script();
        let mut c = call(script, keys, algorithm, "", 0);
        c.arg(pool);
        for ids in [tenants, of_keys] {
            c.arg(ids.len());
            for id in ids {
                c.arg(id.to_string());
            }
        }
        let mut conn = self.conn.clone();
        parse_usage(pool, c.invoke_async(&mut conn).await?)
    }

    /// [`RedisStore::replica_heartbeat`] of a gateway that takes part in the
    /// order. It frees what expired gateways held, as that does.
    pub async fn slot_order_heartbeat(
        &self,
        keys: &SlotKeys,
        gateway: &str,
        algorithm: FairshareAlgorithm,
        ttl: Duration,
    ) -> crate::Result<OrderLive> {
        let mut c = call(crate::order_heartbeat_script(), keys, algorithm, gateway, 0);
        c.arg(ttl.as_millis().max(1) as u64);
        let mut conn = self.conn.clone();
        let mut row = Row::of(c.invoke_async(&mut conn).await?)?;
        Ok(OrderLive {
            live: row.next()?,
            ordered: row.next::<i64>()? == 1,
            tally: row.tally()?,
            script_us: row.script_us()?,
        })
    }

    /// `gateway` stays live and takes no part in the order any more; from
    /// now on it calls [`RedisStore::replica_heartbeat`]. The others hear of
    /// it with their next call.
    pub async fn slot_order_step_out(&self, keys: &SlotKeys, gateway: &str) -> crate::Result<()> {
        // One name for each algorithm.
        let names = ["h", "w"].map(|by| format!("{by}|{gateway}"));
        let mut step_out = redis::cmd("ZREM");
        step_out.arg(&keys.ordering).arg(&names[..]);
        let _: i64 = step_out.query_async(&mut self.conn.clone()).await?;
        Ok(())
    }

    /// [`RedisStore::replica_deregister`] of a gateway that takes part.
    pub async fn slot_order_deregister(
        &self,
        keys: &SlotKeys,
        gateway: &str,
        algorithm: FairshareAlgorithm,
    ) -> crate::Result<()> {
        let script = crate::order_deregister_script();
        let mut c = call(script, keys, algorithm, gateway, 0);
        c.key(keys.view(gateway));
        let mut conn = self.conn.clone();
        let _: i64 = c.invoke_async(&mut conn).await?;
        Ok(())
    }
}
