//! A gateway of v2.17.0, as far as Redis and the gateways beside it can tell:
//! the scripts of that release word for word (`v2_17_0/`), and the arguments
//! it calls them with. Not to be changed with the scripts of today: these
//! are what is already running when a new gateway arrives.

use std::time::Duration;

use obleth_fairshare::shared::*;
use obleth_fairshare::view::{PeerViews, ReplicaView};
use obleth_fairshare::PoolHoldings;
use obleth_redis::SlotKeys;
use redis::aio::MultiplexedConnection;
use redis::{RedisResult, Script};

const HEARTBEAT: &str = include_str!("v2_17_0/heartbeat.lua");
const DEREGISTER: &str = include_str!("v2_17_0/deregister.lua");
const ACQUIRE: &str = include_str!("v2_17_0/acquire.lua");
const RELEASE: &str = include_str!("v2_17_0/release.lua");
const HOLD: &str = include_str!("v2_17_0/hold.lua");
const RECONCILE: &str = include_str!("v2_17_0/reconcile.lua");

#[derive(Clone)]
pub(super) struct OldGateway {
    conn: MultiplexedConnection,
    keys: SlotKeys,
    instance: String,
}

impl OldGateway {
    pub(super) async fn connect(url: &str, keys: &SlotKeys, instance: &str) -> Self {
        let client = redis::Client::open(url).expect("a Redis URL");
        let patience = Duration::from_secs(2);
        let config = redis::AsyncConnectionConfig::new()
            .set_connection_timeout(patience)
            .set_response_timeout(patience);
        let conn = client.get_multiplexed_async_connection_with_config(&config);
        OldGateway {
            conn: conn.await.expect("connect"),
            keys: keys.clone(),
            instance: instance.into(),
        }
    }

    pub(super) async fn heartbeat(&self, ttl: Duration) -> RedisResult<usize> {
        Script::new(HEARTBEAT)
            .key(&self.keys.replicas)
            .key(&self.keys.totals)
            .key(&self.keys.holds)
            .arg(&self.instance)
            .arg(ttl.as_millis() as u64)
            .arg(&self.keys.held_prefix)
            .arg(&self.keys.channel)
            .arg(&self.keys.hold_prefix)
            .invoke_async(&mut self.conn.clone())
            .await
    }

    pub(super) async fn deregister(&self) -> RedisResult<i64> {
        Script::new(DEREGISTER)
            .key(&self.keys.replicas)
            .key(&self.keys.totals)
            .key(self.keys.held(&self.instance))
            .key(self.keys.view(&self.instance))
            .arg(&self.instance)
            .arg(&self.keys.channel)
            .invoke_async(&mut self.conn.clone())
            .await
    }

    async fn claim(&self, claim: SlotClaim) -> RedisResult<(AcquireOutcome, ClusterCounts)> {
        let flag = |on: bool| if on { "1" } else { "0" };
        let (code, pool, global): (i64, i64, i64) = Script::new(ACQUIRE)
            .key(&self.keys.totals)
            .key(self.keys.held(&self.instance))
            .key(&self.keys.replicas)
            .key(&self.keys.holds)
            .arg(&self.instance)
            .arg(&claim.pool)
            .arg(claim.tenant.to_string())
            .arg(claim.key.to_string())
            .arg(claim.pool_cap.max(1))
            .arg(claim.global_cap.max(1))
            .arg(claim.tenant_cap.unwrap_or(0))
            .arg(claim.key_cap.unwrap_or(0))
            .arg(1_000)
            .arg(&self.keys.hold_prefix)
            .arg(&self.keys.channel)
            .arg(claim.hold.as_deref().unwrap_or(""))
            .arg(flag(claim.redeem_only))
            .arg(flag(claim.starving))
            .arg(claim.sibling.as_deref().unwrap_or(""))
            .arg(flag(claim.background))
            .arg(claim.slots.max(1))
            .arg(claim.floor)
            .arg(claim.model_cap)
            .invoke_async(&mut self.conn.clone())
            .await?;
        let outcome = match code {
            1 => AcquireOutcome::Granted,
            2 => AcquireOutcome::Redeemed,
            3 => AcquireOutcome::NotHeld,
            0 => AcquireOutcome::Denied(SlotDenial::Pool),
            -1 => AcquireOutcome::Denied(SlotDenial::Global),
            -2 => AcquireOutcome::Denied(SlotDenial::Tenant),
            -3 => AcquireOutcome::Denied(SlotDenial::Key),
            _ => AcquireOutcome::NotRegistered,
        };
        Ok((outcome, counts(pool, global)))
    }

    async fn give_back(&self, slot: &SlotRelease) -> RedisResult<ClusterCounts> {
        let (_, pool, global): (i64, i64, i64) = Script::new(RELEASE)
            .key(&self.keys.totals)
            .key(self.keys.held(&self.instance))
            .arg(&slot.pool)
            .arg(slot.tenant.to_string())
            .arg(slot.key.to_string())
            .arg(&self.keys.channel)
            .arg(slot.sibling.as_deref().unwrap_or(""))
            .arg(slot.slots.max(1))
            .invoke_async(&mut self.conn.clone())
            .await?;
        Ok(counts(pool, global))
    }

    async fn keep(&self, slot: SlotRelease, hold: SlotHold) -> RedisResult<(bool, ClusterCounts)> {
        if slot.slots > 1 {
            return Ok((false, self.give_back(&slot).await?));
        }
        let (code, pool, global): (i64, i64, i64) = Script::new(HOLD)
            .key(&self.keys.totals)
            .key(self.keys.held(&self.instance))
            .key(&self.keys.holds)
            .key(&self.keys.recent)
            .key(&self.keys.chain)
            .arg(&slot.pool)
            .arg(slot.tenant.to_string())
            .arg(slot.key.to_string())
            .arg(&self.keys.channel)
            .arg(&self.keys.hold_prefix)
            .arg(&hold.id)
            .arg(hold.ttl.as_millis().max(1) as u64)
            .arg(hold.max_held)
            .arg(hold.arrived_ago.as_millis() as u64)
            .arg(hold.remember.as_millis().max(1) as u64)
            .arg(hold.max_run.max(1))
            .invoke_async(&mut self.conn.clone())
            .await?;
        Ok((code == 2, counts(pool, global)))
    }

    async fn report(&self, holdings: Vec<PoolHoldings>) -> RedisResult<ReconcileOutcome> {
        let script = Script::new(RECONCILE);
        let mut call = script.prepare_invoke();
        call.key(&self.keys.totals)
            .key(self.keys.held(&self.instance))
            .key(&self.keys.replicas)
            .arg(&self.instance)
            .arg(&self.keys.channel);
        let mut field = |name: String, n: usize| {
            if n > 0 {
                call.arg(name).arg(n);
            }
        };
        field("g".into(), holdings.iter().map(|h| h.in_flight).sum());
        for h in &holdings {
            field(format!("p|{}", h.pool), h.slots);
            if h.pool.starts_with("b:") {
                field(format!("n|{}", h.pool), h.in_flight);
            }
            for (tenant, n) in &h.tenants {
                field(format!("t|{}|{tenant}", h.pool), *n);
            }
            for (key, n) in &h.keys {
                field(format!("k|{}|{key}", h.pool), *n);
            }
        }
        let code: i64 = call.invoke_async(&mut self.conn.clone()).await?;
        Ok(match code {
            1 => ReconcileOutcome::Synced,
            _ => ReconcileOutcome::NotRegistered,
        })
    }
}

fn counts(pool: i64, global: i64) -> ClusterCounts {
    ClusterCounts {
        pool: pool.max(0) as usize,
        global: global.max(0) as usize,
    }
}

fn failed(e: redis::RedisError) -> SlotError {
    SlotError(e.to_string())
}

impl SharedSlots for OldGateway {
    fn acquire(&self, claim: SlotClaim) -> SlotFuture<(AcquireOutcome, ClusterCounts)> {
        let this = self.clone();
        Box::pin(async move { this.claim(claim).await.map_err(failed) })
    }
    fn release(&self, slot: SlotRelease) -> SlotFuture<ClusterCounts> {
        let this = self.clone();
        Box::pin(async move { this.give_back(&slot).await.map_err(failed) })
    }
    fn hold(&self, slot: SlotRelease, hold: SlotHold) -> SlotFuture<(bool, ClusterCounts)> {
        let this = self.clone();
        Box::pin(async move { this.keep(slot, hold).await.map_err(failed) })
    }
    fn reconcile(&self, holdings: Vec<PoolHoldings>) -> SlotFuture<ReconcileOutcome> {
        let this = self.clone();
        Box::pin(async move { this.report(holdings).await.map_err(failed) })
    }
    // What only pages read is left out.
    fn totals(&self, pools: Vec<String>) -> SlotFuture<(usize, Vec<usize>)> {
        Box::pin(async move { Ok((0, vec![0; pools.len()])) })
    }
    fn publish_view(&self, _: ReplicaView, _: Duration) -> SlotFuture<()> {
        Box::pin(async { Ok(()) })
    }
    fn peer_views(&self) -> SlotFuture<PeerViews> {
        Box::pin(async { Err(SlotError("not read here".into())) })
    }
    fn order(
        &self,
        _: OrderBy,
        _: OrderCall,
    ) -> OrderFuture<obleth_fairshare::cluster::OrderAnswer> {
        unreachable!("v2.17.0 knows no order")
    }
    fn order_usage(
        &self,
        _: obleth_config::FairshareAlgorithm,
        _: String,
        _: Vec<uuid::Uuid>,
        _: Vec<uuid::Uuid>,
    ) -> OrderFuture<obleth_fairshare::cluster::OrderUsage> {
        unreachable!("v2.17.0 knows no order")
    }
}
