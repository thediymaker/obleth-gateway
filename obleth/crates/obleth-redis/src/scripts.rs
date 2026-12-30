//! Atomic Lua scripts: token buckets, replica heartbeats and shared fairshare
//! slots.
//!
//! Budget enforcement must be atomic across many gateway pods, so the
//! check-refill-reserve sequence runs server-side in Redis. Fairness is measured
//! in tokens: we *reserve* an estimate at admission and *reconcile* the true cost
//! after the stream completes.

/// The Redis clock in ms, for scripts that stamp or compare times: pods'
/// clocks differ, and a bucket refilled on one pod's clock and drained on
/// another's would gain or lose tokens by the skew.
macro_rules! redis_clock {
    () => {
        r#"
if redis.replicate_commands then redis.replicate_commands() end
local function now_ms()
  local t = redis.call('TIME')
  return tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
end
"#
    };
}

/// Lua helpers for the in-flight term reservations of one budget scope: a
/// hash (`period`, running totals `tokens` and `cost`, and each reservation's
/// own `t|<id>` and `c|<id>`) and a sorted set of the reservation ids scored
/// by when each expires, on the Redis clock.
///
/// `release` takes one reservation out of the totals; an id that is not held
/// (settled already, expired, or from a rolled period) releases nothing.
/// `purge_reservations` releases a bounded number of the expired ones, so a
/// touch costs the same however many leaked; any left over are released by
/// the next touch and meanwhile only hold budget, never free it. With nothing
/// left in flight the totals are reset to exactly zero, clearing float
/// residue and anything an older version recorded without an id.
macro_rules! term_reservations {
    () => {
        r#"
local function release(rkey, ids, id)
  redis.call('ZREM', ids, id)
  local h = redis.call('HMGET', rkey, 't|' .. id, 'c|' .. id)
  if not h[1] then return end
  local rt = redis.call('HINCRBY', rkey, 'tokens', -tonumber(h[1]))
  if rt < 0 then redis.call('HSET', rkey, 'tokens', 0) end
  redis.call('HINCRBYFLOAT', rkey, 'cost', -(tonumber(h[2]) or 0))
  redis.call('HDEL', rkey, 't|' .. id, 'c|' .. id)
end
local function purge_reservations(rkey, ids, now)
  for _, id in ipairs(redis.call('ZRANGEBYSCORE', ids, '-inf', now, 'LIMIT', 0, 64)) do
    release(rkey, ids, id)
  end
  if redis.call('ZCARD', ids) == 0 and redis.call('EXISTS', rkey) == 1 then
    redis.call('HSET', rkey, 'tokens', 0, 'cost', '0')
  end
end
"#
    };
}

/// Combined admission check: cumulative term budget gate + token-bucket
/// reserve, in one round trip.
///
/// The term gate runs FIRST so a term-exhausted request never reserves bucket
/// tokens it would have no way to refund (the response stream — where
/// reconciliation happens — never runs for rejected requests).
///
/// The gate counts both committed usage (term-usage hash `tokens`/`cost`) and
/// in-flight reservations (the term-reserved totals, see
/// `term_reservations!`), rejecting when `committed + reserved >= cap`. An
/// admitted request adds its estimate as a reservation of its own in the same
/// script, so N concurrent requests at cap-1 cannot all pass. The
/// reservation is only made when the bucket also admits, since rejected
/// requests are never settled.
///
/// Why reservations live in their own short-lived keys: a request that is
/// admitted but never settled (crash, SIGKILL, missed release) would otherwise
/// hold its reservation for the life of a lifetime/term period and eventually
/// block the scope. Each reservation instead expires 10 minutes after it was
/// made, on its own: the others in flight keep holding. Both keys' TTL is set
/// to the newest reservation's expiry, so they go away once all have.
/// Commits at settle time are always exact.
///
/// KEYS[1] = bucket key
/// KEYS[2] = term-usage key (committed usage; `period`, `tokens`, `cost`)
/// KEYS[3] = term-reserved key (in-flight totals and amounts)
/// KEYS[4] = term-reserved expiries (sorted set of reservation ids)
/// ARGV[1] = capacity (burst ceiling, tokens)
/// ARGV[2] = refill_per_ms
/// ARGV[3] = requested tokens, taken from the per-minute bucket
/// ARGV[4] = check_term (0|1)
/// ARGV[5] = period_key (ignored when check_term is 0)
/// ARGV[6] = term token cap ('' = uncapped)
/// ARGV[7] = term cost cap in USD ('' = uncapped)
/// ARGV[8] = estimated cost in USD to reserve
/// ARGV[9] = tokens to reserve against the term cap (absent: ARGV[3])
/// ARGV[10] = reservation id, released by `TERM_RECONCILE`
///
/// An estimate larger than the whole bucket can never fit, so it is admitted
/// when the bucket is full and runs into the bounded debt (floor `-capacity`)
/// instead of being rejected forever. It then takes less than it asked for, at
/// most twice the capacity, so the script says what it took: `RECONCILE` must
/// give back no more than that. Times are the Redis clock's.
///
/// Returns `{status, remaining_tokens, term_tokens, term_cost_string,
/// taken_tokens}` where status is 1 (reserved), 0 (per-minute bucket
/// exhausted), -1 (term budget spent; nothing reserved) or -2 (what is left of
/// the term budget is held by requests in flight; nothing reserved).
/// `term_tokens`/`term_cost` are the committed usage observed by the gate,
/// `taken_tokens` what left the per-minute bucket (0 unless reserved, and
/// without a per-minute limit).
pub const RESERVE_WITH_TERM: &str = concat!(
    redis_clock!(),
    term_reservations!(),
    r#"
local bucket = KEYS[1]
local term   = KEYS[2]
local rkey   = KEYS[3]
local ids    = KEYS[4]
local cap    = tonumber(ARGV[1])
local rate   = tonumber(ARGV[2])
local req    = tonumber(ARGV[3])
local check_term = ARGV[4] == '1'
local period = ARGV[5]
-- what the request holds against the term cap while it runs: its estimate, or
-- more for one that named no output cap (see `RedisStore::reserve_holding`)
local hold = tonumber(ARGV[9]) or req
local now = now_ms()

local term_tokens = 0
local term_cost   = '0'
if check_term then
  local stored = redis.call('HGET', term, 'period')
  if stored ~= period then
    redis.call('DEL', term)
    redis.call('HSET', term, 'period', period)
  end
  -- clears a TTL left by an earlier version (committed usage never expires)
  redis.call('PERSIST', term)
  local t = redis.call('HMGET', term, 'tokens', 'cost')
  term_tokens = tonumber(t[1]) or 0
  term_cost   = t[2] or '0'

  -- reservations of a stale period are discarded, expired ones released
  local rp = redis.call('HGET', rkey, 'period')
  if rp and rp ~= period then
    redis.call('DEL', rkey, ids)
  end
  purge_reservations(rkey, ids, now)
  local r = redis.call('HMGET', rkey, 'tokens', 'cost')
  local reserved_tokens = tonumber(r[1]) or 0
  local reserved_cost   = tonumber(r[2]) or 0
  local cap_tokens = ARGV[6]
  local cap_cost   = ARGV[7]
  -- spent: the budget is used up, and stays so until the period rolls
  if (cap_tokens ~= '' and term_tokens >= tonumber(cap_tokens))
     or (cap_cost ~= '' and tonumber(term_cost) >= tonumber(cap_cost)) then
    return { -1, 0, term_tokens, term_cost, 0 }
  end
  -- held: requests in flight hold what is left, and give back what they do
  -- not use when they finish
  if (cap_tokens ~= '' and term_tokens + reserved_tokens >= tonumber(cap_tokens))
     or (cap_cost ~= '' and tonumber(term_cost) + reserved_cost >= tonumber(cap_cost)) then
    return { -2, 0, term_tokens, term_cost, 0 }
  end
end

local allowed   = 1
local remaining = 0
local taken     = 0
if cap > 0 then
  local data    = redis.call('HMGET', bucket, 'tokens', 'ts')
  local tokens  = tonumber(data[1])
  local ts      = tonumber(data[2])
  if tokens == nil then tokens = cap end
  if ts == nil then ts = now end

  local elapsed = now - ts
  if elapsed < 0 then elapsed = 0 end
  -- a debt made under a higher limit is cut to the floor of the one in force
  tokens = math.min(cap, math.max(tokens, -cap) + elapsed * rate)

  allowed = 0
  if tokens >= req then
    taken = req
    allowed = 1
  elseif req > cap and tokens >= cap then
    -- an estimate above capacity may only drain a full bucket
    taken = math.min(req, tokens + cap)
    allowed = 1
  end
  tokens = tokens - taken

  redis.call('HSET', bucket, 'tokens', tokens, 'ts', now)
  redis.call('PEXPIRE', bucket, 600000)
  remaining = math.floor(tokens)
end

if allowed == 1 and check_term then
  local id = ARGV[10]
  redis.call('HSET', rkey, 'period', period, 't|' .. id, hold, 'c|' .. id, ARGV[8])
  redis.call('HINCRBY', rkey, 'tokens', hold)
  redis.call('HINCRBYFLOAT', rkey, 'cost', ARGV[8])
  redis.call('ZADD', ids, now + 600000, id)
  -- every reservation expires on its own; the keys outlive the newest one
  redis.call('PEXPIRE', rkey, 600000)
  redis.call('PEXPIRE', ids, 600000)
end

return { allowed, remaining, term_tokens, term_cost, taken }
"#
);

/// Settle a finished request with the per-minute bucket: what its reservation
/// took goes back and what it really used comes out.
///
/// KEYS[1] = bucket key
/// ARGV[1] = capacity
/// ARGV[2] = delta (taken - actual; positive refunds, negative charges more).
///           `taken` is what `RESERVE_WITH_TERM` said it took, not the
///           estimate: that can be more, and giving it back would fill the
///           bucket with tokens that never left it.
/// ARGV[3] = refill_per_ms
///
/// The refill since the bucket was last touched counts here, against what the
/// request used over that time, and the bucket is stamped now. Left for the
/// next reserve to add, it would pay off a debt already cut to the floor with
/// time that passed before the debt was made.
///
/// The capacity and rate are those the request was admitted under. When the
/// limit has been raised or lowered since, a settlement never moves a bucket
/// that is outside its own bounds the wrong way: a refund takes nothing from
/// a bucket filled above them, a charge forgives no debt below them.
///
/// Returns remaining tokens.
pub const RECONCILE: &str = concat!(
    redis_clock!(),
    r#"
local key   = KEYS[1]
local cap   = tonumber(ARGV[1])
local delta = tonumber(ARGV[2])

if cap <= 0 then
  return 0
end

local now    = now_ms()
local data   = redis.call('HMGET', key, 'tokens', 'ts')
local stored = tonumber(data[1])
-- a bucket that expired mid-request had long been full again
if stored == nil then stored = cap end
local elapsed = now - (tonumber(data[2]) or now)
if elapsed < 0 then elapsed = 0 end

-- allow a bounded debt so over-budget requests are paid back over time
local tokens = stored + elapsed * tonumber(ARGV[3]) + delta
tokens = math.min(math.max(cap, stored), math.max(math.min(-cap, stored), tokens))

redis.call('HSET', key, 'tokens', tokens, 'ts', now)
redis.call('PEXPIRE', key, 600000)
return math.floor(tokens)
"#
);

/// Add observed usage to a tenant's cumulative term counters, rolling first.
///
/// KEYS[1] = term-usage key
/// KEYS[2] = once key (optional): a marker that this commit was applied, kept
///           five minutes. With it, the same commit sent again changes
///           nothing and returns the totals as they are.
/// ARGV[1] = period_key
/// ARGV[2] = add_tokens
/// ARGV[3] = add_cost (USD)
///
/// Returns `{tokens_after, cost_after_string}`.
pub const TERM_USAGE_ADD: &str = r#"
local key    = KEYS[1]
local period = ARGV[1]

-- a commit sent again after an answer that never came is applied once
if KEYS[2] and not redis.call('SET', KEYS[2], '1', 'NX', 'PX', 300000) then
  local t = redis.call('HMGET', key, 'tokens', 'cost')
  return { tonumber(t[1]) or 0, t[2] or '0' }
end

local stored = redis.call('HGET', key, 'period')
if stored ~= period then
  redis.call('DEL', key)
  redis.call('HSET', key, 'period', period)
end
local tokens = redis.call('HINCRBY', key, 'tokens', tonumber(ARGV[2]))
local cost   = redis.call('HINCRBYFLOAT', key, 'cost', tonumber(ARGV[3]))
-- no TTL: committed usage is budget state, not cache. Under a volatile-*
-- eviction policy a TTL would make it evictable, silently resetting the
-- scope's spend mid-period. PERSIST also clears the 1-year TTL that
-- earlier versions set.
redis.call('PERSIST', key)
return { tokens, cost }
"#;

/// Settle a request admitted by `RESERVE_WITH_TERM` with `reserve_term = 1`:
/// release its reservation and commit its actual usage, atomically.
///
/// KEYS[1] = term-usage key (committed)
/// KEYS[2] = term-reserved key, KEYS[3] = term-reserved expiries (see
///           `RESERVE_WITH_TERM`)
/// KEYS[4] = once key (optional), as for `TERM_USAGE_ADD`
/// ARGV[1] = period_key the reservation was made under
/// ARGV[2] = reservation id
/// ARGV[3] = actual tokens
/// ARGV[4] = actual cost USD
///
/// Only the reservation made under ARGV[2] is released, so a settle that
/// arrives after its reservation expired, or after the period rolled,
/// releases nothing and leaves every other request's reservation as it is.
/// The commit always happens, once per once key. If the committed counters
/// have since rolled to another period, the actual usage is counted against
/// the current period (rolling back here would wipe the newer period's
/// usage).
///
/// Returns `{tokens_after, cost_after_string}`.
pub const TERM_RECONCILE: &str = concat!(
    redis_clock!(),
    term_reservations!(),
    r#"
local key    = KEYS[1]
local rkey   = KEYS[2]
local ids    = KEYS[3]
local period = ARGV[1]

-- a commit sent again after an answer that never came is applied once
if KEYS[4] and not redis.call('SET', KEYS[4], '1', 'NX', 'PX', 300000) then
  local t = redis.call('HMGET', key, 'tokens', 'cost')
  return { tonumber(t[1]) or 0, t[2] or '0' }
end

release(rkey, ids, ARGV[2])
purge_reservations(rkey, ids, now_ms())

if not redis.call('HGET', key, 'period') then
  redis.call('HSET', key, 'period', period)
end

local tokens = redis.call('HINCRBY', key, 'tokens', tonumber(ARGV[3]))
local cost   = redis.call('HINCRBYFLOAT', key, 'cost', tonumber(ARGV[4]))
redis.call('PERSIST', key)
return { tokens, cost }
"#
);

// ---------------------------------------------------------------------------
// Shared fairshare slots
//
// Cluster-wide admission slots live in two kinds of hash, both without a TTL
// so volatile-lru never evicts them:
//
// - the totals hash (`obleth:fairshare:slots`): the cluster-wide count per
//   limit, `g` for every pool together, `p|<pool>` per pool, and
//   `t|<pool>|<tenant>` and `k|<pool>|<key>` per tenant and key in a pool,
//   all counting requests except `p|<pool>`, which counts slots: one per
//   request, or more for a background request with a long prompt; a
//   background pool also counts its requests in `n|<pool>`, since each runs
//   as one sequence on the model's servers whatever slots it holds;
//   plus wait markers (`w|<pool>`, and `w` for the global ceiling) holding
//   the Redis time until which some replica is waiting for a slot there
//   (`wc`: how many slots the order gave while one waited at the ceiling),
//   with `ws|<pool>` the slots of the last background request refused there,
//   and starving markers (`wa|<pool>`) until which a request there has
//   waited too long for slots to be held;
// - one holdings hash per replica (`obleth:fairshare:held:<instance>`) with
//   the same count fields for what that replica holds;
// - one holdings hash per held slot (`obleth:fairshare:hold:<id>`, session
//   affinity), with the fields of the one slot it keeps for a session's next
//   step and `h|<pool>`, which the totals also count per pool. The held
//   slots' ids are in a sorted set (`obleth:fairshare:holds`) scored by
//   expiry on the Redis clock, and every slot script, and the heartbeat,
//   frees the ones that ran out (`purge_holds`), as a dead replica's
//   holdings are freed. Each pool's held slot ids are also in a sorted set
//   of its own (`obleth:fairshare:holds:<pool>`, the same scores), changed
//   with the first in the same scripts, so freeing one pool's held slots
//   reads only that pool's. A second sorted set (`obleth:fairshare:recent`)
//   scores each session's hold id by when its last step finished, so a
//   step can be told to have followed straight on from the one before
//   whichever replica either ran on, and a hash (`obleth:fairshare:chain`)
//   counts the holds a session has had in a row while the pool was waited
//   on, so no session keeps a slot from waiters on other replicas for long.
//
// Every change to a holdings hash is applied to the totals in the same
// script, so the totals are always the sum of the holdings. A replica's
// holdings are reclaimed when its heartbeat expires from the replica set, by
// whichever live replica heartbeats next. A release only frees what its
// replica's holdings record, so a release that arrives after a reclaim is a
// no-op instead of freeing someone else's slot. Counts at zero are deleted.
//
// Releases, reconciles and reclaims publish the freed pool's id on the
// release channel, but only while a wait marker for that pool (or the global
// ceiling) is current, so an uncontended fleet publishes nothing.
//
// Separately, each replica keeps its scheduler view for dashboards in a
// string key of its own (`obleth:fairshare:view:<instance>`), rewritten every
// couple of seconds with a short TTL. Only the admission scripts above decide
// anything; the views are read by `PEER_VIEWS` and never by them.
// ---------------------------------------------------------------------------

/// Lua helpers shared by the slot scripts: the Redis clock in ms, a counter
/// adjustment that deletes the field at zero, the release wakeup, the
/// reclaim of one replica's holdings, and the freeing of held slots, which
/// keeps each pool's index of them (`pool_holds`) in step with the set of
/// all of them.
macro_rules! slot_helpers {
    () => {
        r#"
if redis.replicate_commands then redis.replicate_commands() end
local function now_ms()
  local t = redis.call('TIME')
  return tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
end
-- While there is a cluster-wide order (see below), whose own call this is not:
-- which counts of tenants and keys the call changes, for the order to take in.
-- `lines`, `pools` and `outside` are keys of the order. It may be one that no
-- gateway follows any more, so past a limit one mark stands for all changes:
-- who takes the order up again starts anew.
--
-- Only counts of pools that have an order now matter to it: it reads those of
-- others when it makes theirs. A model set aside has none.
local order_lines, order_outside, order_pools, order_told
local in_order = {}
local function tell_order(lines, pools, outside)
  if redis.call('EXISTS', lines, pools) > 0 then
    order_lines, order_pools, order_outside = lines, pools, outside
  end
end
local function changed(field)
  if order_outside and not order_told then
    local pool = string.match(field, '^[tk]|(.*)|[^|]*$')
    if pool and in_order[pool] == nil then
      in_order[pool] = redis.call('SISMEMBER', order_pools, pool) == 1
    end
    if pool and in_order[pool] and order_told == nil then
      order_told = redis.call('HGET', order_lines, '!') == '2'
    end
    if pool and in_order[pool] and not order_told then
      redis.call('ZADD', order_outside, 0, field)
      order_told = redis.call('ZCARD', order_outside) > 1000
      if order_told then redis.call('DEL', order_outside) end
      redis.call('HSET', order_lines, '!', order_told and 2 or 1)
    end
  end
end
local function adjust(key, field, n)
  local v = redis.call('HINCRBY', key, field, n)
  changed(field)
  if v <= 0 then redis.call('HDEL', key, field) end
  return v
end
local function wake(totals, pool, channel, now)
  local w = redis.call('HMGET', totals, 'w|' .. pool, 'w')
  local wp, wg = tonumber(w[1]) or 0, tonumber(w[2]) or 0
  if wp > now or wg > now then
    redis.call('PUBLISH', channel, pool)
  end
  if wp ~= 0 and wp <= now then redis.call('HDEL', totals, 'w|' .. pool, 'ws|' .. pool) end
  if wg ~= 0 and wg <= now then redis.call('HDEL', totals, 'w') end
end
local function reclaim(totals, held, channel, now)
  local h = redis.call('HGETALL', held)
  for i = 1, #h, 2 do
    local n = tonumber(h[i + 1]) or 0
    if n > 0 then
      adjust(totals, h[i], -n)
      if string.sub(h[i], 1, 2) == 'p|' then
        wake(totals, string.sub(h[i], 3), channel, now)
      end
    end
  end
  redis.call('DEL', held)
end
local function pool_holds(holds, pool)
  return holds .. ':' .. pool
end
local function free_hold(totals, holds, prefix, channel, now, id)
  local hold = prefix .. id
  for _, f in ipairs(redis.call('HKEYS', hold)) do
    if string.sub(f, 1, 2) == 'h|' then
      redis.call('ZREM', pool_holds(holds, string.sub(f, 3)), id)
    end
  end
  reclaim(totals, hold, channel, now)
  redis.call('ZREM', holds, id)
end
-- Slots the order has on offer are held too, and only it takes them back: an
-- offer whose slot was free again would still be collected.
local function purge_holds(totals, holds, prefix, channel, now)
  for _, id in ipairs(redis.call('ZRANGEBYSCORE', holds, '-inf', now)) do
    if not (order_outside and string.sub(id, 1, 6) == 'offer:') then
      free_hold(totals, holds, prefix, channel, now, id)
    end
  end
end
local function free_pool_holds(totals, holds, prefix, channel, now, pool, keep)
  for _, id in ipairs(redis.call('ZRANGE', pool_holds(holds, pool), 0, -1)) do
    if id ~= keep then
      free_hold(totals, holds, prefix, channel, now, id)
    end
  end
end
"#
    };
}

/// Register one gateway replica's heartbeat, reclaim the slot holdings of
/// every replica whose heartbeat has expired, and count the live replicas, in
/// one round trip.
///
/// KEYS[1] = replica set (sorted set: member = instance id, score = expiry ms)
/// KEYS[2] = slot totals hash, KEYS[3] = held slot ids (sorted set; each
/// pool's own is its name with `:<pool>` appended)
/// ARGV[1] = instance id
/// ARGV[2] = heartbeat TTL in ms
/// ARGV[3] = holdings hash prefix (the instance id is appended)
/// ARGV[4] = release channel
/// ARGV[5] = held slot hash prefix (the id is appended)
///
/// Held slots that ran out are freed too, so they never outlast the next
/// heartbeat when no claim comes along to free them.
///
/// Expiry is scored on the Redis clock (`TIME`), not the caller's, so skew
/// between pods cannot keep a dead replica counted or drop a live one. Expired
/// members are pruned on every call, so a crashed replica stops being counted
/// one TTL after its last heartbeat, and its slots return to the fleet at the
/// same moment. A live replica's holdings are never touched. The set itself
/// carries no TTL: it is one member per live replica, and under the chart's
/// volatile-lru policy a TTL would make it evictable, briefly collapsing
/// every replica's count to 1.
///
/// The holdings keys are derived from the member names inside the script,
/// which a standalone Redis (the only topology the gateway supports) allows.
///
/// Returns the live replica count, this one included.
pub const REPLICA_HEARTBEAT: &str = concat!(
    slot_helpers!(),
    r#"
local key = KEYS[1]
local ttl = tonumber(ARGV[2])
local now = now_ms()

redis.call('ZADD', key, now + ttl, ARGV[1])
local expired = redis.call('ZRANGEBYSCORE', key, '-inf', now)
for _, instance in ipairs(expired) do
  reclaim(KEYS[2], ARGV[3] .. instance, ARGV[4], now)
end
redis.call('ZREMRANGEBYSCORE', key, '-inf', now)
purge_holds(KEYS[2], KEYS[3], ARGV[5], ARGV[4], now)
return redis.call('ZCARD', key)
"#
);

/// Deregister a replica on clean shutdown: drop it from the replica set and
/// its scheduler view, and free anything its holdings still record (normally
/// nothing, once drained).
///
/// KEYS[1] = replica set, KEYS[2] = slot totals hash, KEYS[3] = its holdings,
/// KEYS[4] = its view
/// ARGV[1] = instance id, ARGV[2] = release channel
pub const REPLICA_DEREGISTER: &str = concat!(
    slot_helpers!(),
    r#"
reclaim(KEYS[2], KEYS[3], ARGV[2], now_ms())
redis.call('ZREM', KEYS[1], ARGV[1])
redis.call('DEL', KEYS[4])
return 1
"#
);

/// The scheduler views of every other live replica, for the cluster-wide
/// dashboard view, in one round trip.
///
/// KEYS[1] = replica set
/// ARGV[1] = view key prefix (the instance id is appended)
/// ARGV[2] = the calling replica's id, left out
///
/// Live is the heartbeat's rule: expiry, on the Redis clock, still ahead.
/// The view keys are derived from the member names inside the script, as the
/// heartbeat derives the holdings keys. Read only.
///
/// Returns `{live, {instance, view, ms left}, ...}`: how many replicas are
/// live, then each other live replica that has a view, with the view and the
/// time it has left to live.
pub const PEER_VIEWS: &str = concat!(
    slot_helpers!(),
    r#"
local live = redis.call('ZRANGEBYSCORE', KEYS[1], now_ms() + 1, '+inf')
local out = { #live }
for _, instance in ipairs(live) do
  if instance ~= ARGV[2] then
    local key = ARGV[1] .. instance
    local view = redis.call('GET', key)
    if view then
      table.insert(out, { instance, view, redis.call('PTTL', key) })
    end
  end
end
return out
"#
);

/// Take one cluster-wide slot, checked against every limit at once.
///
/// KEYS[1] = slot totals hash, KEYS[2] = this replica's holdings,
/// KEYS[3] = replica set, KEYS[4] = held slot ids (and, with `:<pool>`
/// appended, each pool's), KEYS[5..7] = keys of the order (`tell_order`)
/// ARGV[1] = instance id, ARGV[2] = pool id, ARGV[3] = tenant, ARGV[4] = key
/// ARGV[5] = pool cap, ARGV[6] = global cap,
/// ARGV[7] = tenant cap (0: none), ARGV[8] = key cap (0: none)
/// ARGV[9] = how long a refusal marks the pool as waited on, in ms
/// ARGV[10] = held slot hash prefix, ARGV[11] = release channel,
/// ARGV[12] = id of a slot held for this claim's session ('' for none),
/// ARGV[13] = '1' to take only that held slot,
/// ARGV[14] = '1' when a request for the pool has waited too long to keep
/// yielding to held slots
/// ARGV[15] = the same model's other pool ('' for none): its count is added
/// to this pool's when checking the pool cap
/// ARGV[16] = '1' for a background claim: any refusal marks only its own
/// pool as waited on, never the global ceiling
/// ARGV[17] = slots the claim takes in the pool (missing: 1); the global,
/// tenant and key counts take one whatever it is, and so does a background
/// pool's request count (`n|<pool>`)
/// ARGV[18] = the model's background floor (missing: 0, none), ARGV[19] =
/// the model's whole pool, interactive and background together
///
/// A replica whose heartbeat has expired may not take slots: its holdings
/// are about to be (or have been) reclaimed. Held slots that ran out are
/// freed first. A claim with ARGV[14] marks the pool as starving for ARGV[9]
/// (`wa|<pool>`), so no slot is held there meanwhile, and frees the pool's
/// held slots other than its own. If a slot is still held under ARGV[12], the claim takes it
/// over: its counts move into this replica's holdings and the totals stay as
/// they are, since it never stopped counting. A claim for a held slot alone
/// stops there when none is held. Otherwise, if the pool has room for
/// ARGV[17] slots (or holds none at all and is not full with its other
/// pool, so a claim bigger than the room runs alone), and the global count,
/// the tenant and the key are all under their caps, all four counters are
/// taken together, the pool's by ARGV[17] and the rest by one, in the
/// totals and in the holdings; if any is
/// at its cap nothing is taken and the pool (or, for the global ceiling, the
/// ceiling) is marked as waited on, so the next release there publishes.
/// A background claim (ARGV[16]) is refused as pool full while its model's
/// interactive pool (ARGV[15]) or the global ceiling is marked as waited on
/// on any replica: a slot freed while an interactive request waits anywhere
/// goes to that request, never to background work that reached it first;
/// except under the floor (ARGV[18]): a background claim that keeps its pool
/// within the floor takes a slot if the whole model (ARGV[19]) has room for
/// one more request.
///
/// The model's room counts requests, since each runs as one sequence on its
/// servers: an interactive claim counts its background pool by the requests
/// it runs (`n|<pool>`; its slots where an older replica kept no count),
/// not by the slots their prompts take there, which only bound the
/// background pool's own share and floor. While the background pool is
/// marked as waited on and the request refused there last (`ws|<pool>`)
/// would fit within its floor, the interactive claim also leaves one free
/// for it, so background work on a full model still moves, without slots
/// standing empty for a request that could not take them.
///
/// Returns `{code, pool count, global count}`, counts after the call. Codes:
/// 1 granted, 2 took over a held slot, 3 no slot held (claim for a held
/// slot alone), 0 pool full, -1 global ceiling full, -2 tenant cap, -3 key
/// cap, -4 not live.
pub const SLOT_ACQUIRE: &str = concat!(
    slot_helpers!(),
    r#"
local totals, held = KEYS[1], KEYS[2]
tell_order(KEYS[5], KEYS[6], KEYS[7])
local pool = ARGV[2]
local pf = 'p|' .. pool
local tf = 't|' .. pool .. '|' .. ARGV[3]
local kf = 'k|' .. pool .. '|' .. ARGV[4]
local now = now_ms()

local live = tonumber(redis.call('ZSCORE', KEYS[3], ARGV[1]))
if live == nil or live <= now then
  local c = redis.call('HMGET', totals, 'g', pf)
  return { -4, tonumber(c[2]) or 0, tonumber(c[1]) or 0 }
end

purge_holds(totals, KEYS[4], ARGV[10], ARGV[11], now)
if ARGV[14] == '1' then
  redis.call('HSET', totals, 'wa|' .. pool, now + tonumber(ARGV[9]))
  free_pool_holds(totals, KEYS[4], ARGV[10], ARGV[11], now, pool, ARGV[12])
end
local c = redis.call('HMGET', totals, 'g', pf, tf, kf, 'n|' .. pool, 'wc')
local g, p = tonumber(c[1]) or 0, tonumber(c[2]) or 0
local tn, kn = tonumber(c[3]) or 0, tonumber(c[4]) or 0
local pn = tonumber(c[5]) or p

if ARGV[12] ~= '' then
  local hold = ARGV[10] .. ARGV[12]
  local h = redis.call('HGETALL', hold)
  if #h > 0 then
    for i = 1, #h, 2 do
      local n = tonumber(h[i + 1]) or 0
      if string.sub(h[i], 1, 2) == 'h|' then
        adjust(totals, h[i], -n)
        redis.call('ZREM', pool_holds(KEYS[4], string.sub(h[i], 3)), ARGV[12])
      else
        redis.call('HINCRBY', held, h[i], n)
      end
    end
    redis.call('DEL', hold)
    redis.call('ZREM', KEYS[4], ARGV[12])
    return { 2, p, g }
  end
  if ARGV[13] == '1' then
    return { 3, p, g }
  end
end

local tcap, kcap = tonumber(ARGV[7]), tonumber(ARGV[8])
local background = ARGV[16] == '1'
local slots = math.max(1, tonumber(ARGV[17] or '1') or 1)
-- The model's other pool: the slots it holds, the requests it runs, and,
-- for a background pool, whether it waits and for how many slots.
local sib, sibn, sibw, sibws = 0, 0, 0, 1
if ARGV[15] ~= '' then
  local s = redis.call('HMGET', totals, 'p|' .. ARGV[15], 'n|' .. ARGV[15],
    'w|' .. ARGV[15], 'ws|' .. ARGV[15])
  sib = tonumber(s[1]) or 0
  sibn = tonumber(s[2]) or sib
  sibw = tonumber(s[3]) or 0
  sibws = tonumber(s[4]) or 1
end
local code = 1
local yield = false
local floor = tonumber(ARGV[18] or '0') or 0
local under_floor = background and p + slots <= floor
  and pn + sibn + 1 <= (tonumber(ARGV[19] or '0') or 0)
if background and not under_floor then
  local w = redis.call('HMGET', totals, 'w|' .. ARGV[15], 'w')
  yield = (tonumber(w[1]) or 0) > now or (tonumber(w[2]) or 0) > now
end
local reserved = sibn
if not background and sibw > now and sib + sibws <= floor then
  reserved = sibn + 1
end
local pcap = tonumber(ARGV[5])
local fits = under_floor or p + reserved + slots <= pcap or (p == 0 and reserved < pcap)
if yield or not fits then code = 0
elseif g >= tonumber(ARGV[6]) then code = -1
elseif tcap > 0 and tn >= tcap then code = -2
elseif kcap > 0 and kn >= kcap then code = -3
end
if code ~= 1 then
  local mark = 'w|' .. pool
  if code == -1 and not background then mark = 'w' end
  redis.call('HSET', totals, mark, now + tonumber(ARGV[9]))
  if background then redis.call('HSET', totals, 'ws|' .. pool, slots) end
  return { code, p, g }
end

local counted = { 'g', tf, kf }
if background then counted[4] = 'n|' .. pool end
for _, f in ipairs(counted) do
  redis.call('HINCRBY', totals, f, 1)
  redis.call('HINCRBY', held, f, 1)
  changed(f)
end
redis.call('HINCRBY', totals, pf, slots)
redis.call('HINCRBY', held, pf, slots)
-- It has had its turn at the global ceiling (`O.ceiling_of`).
if c[6] and not background then redis.call('HDEL', totals, 'wc') end
return { 1, p + slots, g + 1 }
"#
);

/// Give back one request's slots this replica holds.
///
/// KEYS[1] = slot totals hash, KEYS[2] = this replica's holdings,
/// KEYS[3..5] = keys of the order (`tell_order`)
/// ARGV[1] = pool id, ARGV[2] = tenant, ARGV[3] = key, ARGV[4] = release
/// channel, ARGV[5] = the same model's other pool ('' for none),
/// ARGV[6] = the slots its claim took in the pool (missing: 1)
///
/// The pool count drops by ARGV[6] and the global, tenant and key counts
/// (and a background pool's request count) by one, each only as far as
/// this replica's holdings still record it, so a
/// release after a reclaim or a reconcile that already dropped the slot
/// frees nothing twice. Publishes the pool id when a slot
/// was freed and someone is waiting on the pool or the ceiling, and the
/// other pool's id when someone is waiting there.
///
/// Returns `{freed (0|1), pool count, global count}`.
pub const SLOT_RELEASE: &str = concat!(
    slot_helpers!(),
    r#"
local totals, held = KEYS[1], KEYS[2]
tell_order(KEYS[3], KEYS[4], KEYS[5])
local pool = ARGV[1]
local pf = 'p|' .. pool
local slots = math.max(1, tonumber(ARGV[6] or '1') or 1)
local freed = 0
for _, f in ipairs({ 'g', pf, 't|' .. pool .. '|' .. ARGV[2], 'k|' .. pool .. '|' .. ARGV[3], 'n|' .. pool }) do
  local h = tonumber(redis.call('HGET', held, f)) or 0
  if h > 0 then
    local n = 1
    if f == pf then n = math.min(slots, h) end
    adjust(held, f, -n)
    adjust(totals, f, -n)
    if f == pf then freed = 1 end
  end
end
if freed == 1 then
  wake(totals, pool, ARGV[4], now_ms())
  if ARGV[5] ~= nil and ARGV[5] ~= '' then wake(totals, ARGV[5], ARGV[4], now_ms()) end
end
local c = redis.call('HMGET', totals, pf, 'g')
return { freed, tonumber(c[1]) or 0, tonumber(c[2]) or 0 }
"#
);

/// Keep one slot this replica holds for a session's next step, instead of
/// giving it back.
///
/// KEYS[1] = slot totals hash, KEYS[2] = this replica's holdings,
/// KEYS[3] = held slot ids (and, with `:<pool>` appended, each pool's),
/// KEYS[4] = sessions' last finished steps,
/// KEYS[5] = sessions' holds in a row while waited on,
/// KEYS[6..8] = keys of the order (`tell_order`)
/// ARGV[1] = pool id, ARGV[2] = tenant, ARGV[3] = key, ARGV[4] = release
/// channel, ARGV[5] = held slot hash prefix, ARGV[6] = hold id,
/// ARGV[7] = how long to hold it, in ms, ARGV[8] = most slots the pool may
/// have held at once, ARGV[9] = how long ago the finished step arrived, in
/// ms, ARGV[10] = how long a session's last finish is remembered, in ms,
/// ARGV[11] = most holds in a row while the pool is waited on
///
/// Held slots that ran out are freed first, and finishes older than
/// ARGV[10] forgotten with their counts. This finish is recorded under the
/// id. Then, if the step arrived within ARGV[7] of the session's previous
/// step finishing, no claim has marked the pool as starving lately (see
/// `SLOT_ACQUIRE`), the session has had fewer than ARGV[11] holds in a row
/// while some replica waited on the pool (or the ceiling) or nobody waits
/// now, this replica holds a slot in the pool, the pool has fewer than
/// ARGV[8] held and nothing is held under the id yet, the slot's counts
/// move from this replica's
/// holdings to the held slot's hash, which also counts `h|<pool>` (in the
/// totals too), and the id is scored by expiry. The totals' `g`, `p|`, `t|`,
/// `k|` and `n|` stay as they are: a held slot still counts against every
/// limit.
/// A hold while the pool is waited on adds one to the session's count, one
/// while nobody waits clears it. Otherwise the slot is released exactly as
/// `SLOT_RELEASE` does and the count is cleared: the session has given way.
///
/// Returns `{code, pool count, global count}`: 2 held, else what
/// `SLOT_RELEASE` returns (1 freed, 0 nothing to free).
pub const SLOT_HOLD: &str = concat!(
    slot_helpers!(),
    r#"
local totals, held, holds, recent, chain = KEYS[1], KEYS[2], KEYS[3], KEYS[4], KEYS[5]
tell_order(KEYS[6], KEYS[7], KEYS[8])
local pool = ARGV[1]
local pf = 'p|' .. pool
local hf = 'h|' .. pool
local now = now_ms()
purge_holds(totals, holds, ARGV[5], ARGV[4], now)
local cutoff = now - tonumber(ARGV[10])
for _, id in ipairs(redis.call('ZRANGEBYSCORE', recent, '-inf', cutoff)) do
  redis.call('HDEL', chain, id)
end
redis.call('ZREMRANGEBYSCORE', recent, '-inf', cutoff)
local prev = tonumber(redis.call('ZSCORE', recent, ARGV[6]))
redis.call('ZADD', recent, now, ARGV[6])
local chained = prev ~= nil and (now - tonumber(ARGV[9])) - prev <= tonumber(ARGV[7])
local w = redis.call('HMGET', totals, 'w|' .. pool, 'w', 'wa|' .. pool)
local waited = (tonumber(w[1]) or 0) > now or (tonumber(w[2]) or 0) > now
local starving = (tonumber(w[3]) or 0) > now
if w[3] and not starving then redis.call('HDEL', totals, 'wa|' .. pool) end
local run = tonumber(redis.call('HGET', chain, ARGV[6])) or 0
local fields = { 'g', pf, 't|' .. pool .. '|' .. ARGV[2], 'k|' .. pool .. '|' .. ARGV[3], 'n|' .. pool }
local hold = ARGV[5] .. ARGV[6]

if chained
  and not starving
  and (not waited or run < tonumber(ARGV[11]))
  and (tonumber(redis.call('HGET', held, pf)) or 0) > 0
  and (tonumber(redis.call('HGET', totals, hf)) or 0) < tonumber(ARGV[8])
  and redis.call('EXISTS', hold) == 0 then
  for _, f in ipairs(fields) do
    if (tonumber(redis.call('HGET', held, f)) or 0) > 0 then
      adjust(held, f, -1)
      redis.call('HINCRBY', hold, f, 1)
    end
  end
  redis.call('HINCRBY', hold, hf, 1)
  redis.call('HINCRBY', totals, hf, 1)
  redis.call('ZADD', holds, now + tonumber(ARGV[7]), ARGV[6])
  redis.call('ZADD', pool_holds(holds, pool), now + tonumber(ARGV[7]), ARGV[6])
  if waited then
    redis.call('HSET', chain, ARGV[6], run + 1)
  else
    redis.call('HDEL', chain, ARGV[6])
  end
  local c = redis.call('HMGET', totals, pf, 'g')
  return { 2, tonumber(c[1]) or 0, tonumber(c[2]) or 0 }
end

redis.call('HDEL', chain, ARGV[6])
local freed = 0
for _, f in ipairs(fields) do
  if (tonumber(redis.call('HGET', held, f)) or 0) > 0 then
    adjust(held, f, -1)
    adjust(totals, f, -1)
    if f == pf then freed = 1 end
  end
end
if freed == 1 then wake(totals, pool, ARGV[4], now) end
local c = redis.call('HMGET', totals, pf, 'g')
return { freed, tonumber(c[1]) or 0, tonumber(c[2]) or 0 }
"#
);

/// Replace everything this replica is recorded as holding.
///
/// KEYS[1] = slot totals hash, KEYS[2] = this replica's holdings,
/// KEYS[3] = replica set, KEYS[4..6] = keys of the order (`tell_order`)
/// ARGV[1] = instance id, ARGV[2] = release channel,
/// ARGV[3..] = field, count pairs (the fields of the totals hash)
///
/// The old holdings are taken out of the totals and the new ones put in, so
/// drift from a lost release or a timed-out call is repaired. Refused (and
/// nothing written) when the replica is not live, like a claim. Publishes
/// for any pool whose count this lowered while it is waited on.
///
/// Returns 1, or -4 when the replica is not live.
pub const SLOT_RECONCILE: &str = concat!(
    slot_helpers!(),
    r#"
local totals, held = KEYS[1], KEYS[2]
tell_order(KEYS[4], KEYS[5], KEYS[6])
local now = now_ms()
local live = tonumber(redis.call('ZSCORE', KEYS[3], ARGV[1]))
if live == nil or live <= now then
  return -4
end

local new = {}
for i = 3, #ARGV, 2 do
  local n = tonumber(ARGV[i + 1]) or 0
  if n > 0 then new[ARGV[i]] = n end
end
local old = {}
local h = redis.call('HGETALL', held)
for i = 1, #h, 2 do old[h[i]] = tonumber(h[i + 1]) or 0 end

local lowered = {}
for f, n in pairs(old) do
  local d = (new[f] or 0) - n
  if d ~= 0 then adjust(totals, f, d) end
  if d < 0 and string.sub(f, 1, 2) == 'p|' then table.insert(lowered, string.sub(f, 3)) end
end
for f, n in pairs(new) do
  if old[f] == nil then adjust(totals, f, n) end
end

redis.call('DEL', held)
for f, n in pairs(new) do redis.call('HSET', held, f, n) end
for _, pool in ipairs(lowered) do wake(totals, pool, ARGV[2], now) end
return 1
"#
);

/// Add one crash-guard strike to the hash at `KEYS[1]` (`n` strikes, `last`
/// strike time). A strike more than `ARGV[2]` ms after the previous one starts
/// the count again: only engine deaths close together add up. The hash
/// expires `ARGV[3]` seconds after its last strike.
///
/// ARGV: window ms, ttl secs. Returns the strike count. Times are the Redis
/// clock's.
pub const CRASH_STRIKE: &str = concat!(
    redis_clock!(),
    r#"
local now = now_ms()
local last = redis.call('HGET', KEYS[1], 'last')
if last and (now - tonumber(last)) > tonumber(ARGV[1]) then
  redis.call('DEL', KEYS[1])
end
local n = redis.call('HINCRBY', KEYS[1], 'n', 1)
redis.call('HSET', KEYS[1], 'last', now)
redis.call('EXPIRE', KEYS[1], tonumber(ARGV[2]))
return n
"#
);

/// Write resolver entries as an admin change: each value, and a fence that
/// stamps the entry with a new revision for `ARGV[1]` ms. A refresh whose
/// snapshot predates that revision leaves the entry alone (see
/// [`RESOLVED_REFRESH`]).
///
/// KEYS[1] = revision counter, then per entry: its fence, then its value key
/// ARGV[1] = fence ttl ms, then one value per entry
pub const RESOLVED_WRITE: &str = r#"
local rev = redis.call('INCR', KEYS[1])
for i = 2, #KEYS, 2 do
  redis.call('SET', KEYS[i], rev, 'PX', tonumber(ARGV[1]))
  redis.call('SET', KEYS[i + 1], ARGV[i / 2 + 1])
end
return rev
"#;

/// Delete resolver entries as an admin change, fencing each as
/// [`RESOLVED_WRITE`] does, so a refresh from an older snapshot cannot bring
/// one back.
///
/// KEYS[1] = revision counter, then per entry: its fence, then its
/// `ARGV[2]` keys
/// ARGV[1] = fence ttl ms, ARGV[2] = keys per entry
pub const RESOLVED_DELETE: &str = r#"
local rev = redis.call('INCR', KEYS[1])
local per = tonumber(ARGV[2]) + 1
for i = 2, #KEYS, per do
  redis.call('SET', KEYS[i], rev, 'PX', tonumber(ARGV[1]))
  for j = i + 1, i + per - 1 do
    redis.call('DEL', KEYS[j])
  end
end
return rev
"#;

/// Write resolver entries from a snapshot of Postgres taken at revision
/// `ARGV[1]`: an entry fenced by a later admin change keeps that change, and
/// an entry already holding the value is not written again.
///
/// KEYS: per entry, its fence, then its value key
/// ARGV[1] = snapshot revision, then one value per entry
/// Returns the 1-based positions of the entries written.
pub const RESOLVED_REFRESH: &str = r#"
local since = tonumber(ARGV[1])
local written = {}
for i = 1, #KEYS, 2 do
  local n = (i + 1) / 2
  local fence = redis.call('GET', KEYS[i])
  if not fence or tonumber(fence) <= since then
    local value = ARGV[n + 1]
    if redis.call('GET', KEYS[i + 1]) ~= value then
      redis.call('SET', KEYS[i + 1], value)
      written[#written + 1] = n
    end
  end
end
return written
"#;

/// Delete resolver entries a snapshot of Postgres taken at revision
/// `ARGV[1]` no longer lists, except one fenced by a later admin change.
///
/// KEYS: per entry, its fence, then its `ARGV[2]` keys (the value key first)
/// ARGV[1] = snapshot revision, ARGV[2] = keys per entry
/// Returns the 1-based positions of the entries deleted.
pub const RESOLVED_REFRESH_DELETE: &str = r#"
local since = tonumber(ARGV[1])
local per = tonumber(ARGV[2]) + 1
local deleted = {}
for i = 1, #KEYS, per do
  local fence = redis.call('GET', KEYS[i])
  if not fence or tonumber(fence) <= since then
    local gone = 0
    for j = i + 1, i + per - 1 do
      gone = gone + redis.call('DEL', KEYS[j])
    end
    if gone > 0 then
      deleted[#deleted + 1] = (i - 1) / per + 1
    end
  end
end
return deleted
"#;

/// Take or renew a lease: held by `ARGV[1]` for `ARGV[2]` ms from now when
/// it is free or already theirs.
///
/// KEYS[1] = lease. Returns 1 when `ARGV[1]` holds it, 0 when another does.
pub const LEASE: &str = r#"
local holder = redis.call('GET', KEYS[1])
if holder and holder ~= ARGV[1] then
  return 0
end
redis.call('SET', KEYS[1], ARGV[1], 'PX', tonumber(ARGV[2]))
return 1
"#;

/// Delete a lease if the caller holds it. KEYS[1] = the lease; ARGV[1] = the
/// holder. Returns 1 when it was deleted.
pub const LEASE_RELEASE: &str = r#"
if redis.call('GET', KEYS[1]) == ARGV[1] then return redis.call('DEL', KEYS[1]) end
return 0
"#;

// ---------------------------------------------------------------------------
// The cluster-wide order of the shared slots
//
// Which request goes next, for all gateways together. The Lua is in files of
// its own under `scripts/`, put together here: what every script reads and
// writes with, the order of one pool, the frame of a call, and the script.
// They do step by step what `obleth_fairshare::cluster::ClusterOrder` does in
// memory, whose text explains the rules; a test compares the two call by
// call. Gateways call them while all that are live do.
//
// A script keeps what it changes to itself until it is done, then writes it
// all. So one that fails on the way (an argument that makes no sense, a key
// of the wrong type) has changed nothing, and one that Redis refuses for want
// of memory is refused at its first write. The one exception, forgetting an
// order that is no longer good, is done first and is whole by itself.
//
// Redis runs the whole text of a script at every call, so what is in it costs
// time even where it is not used. Most of it is therefore in sections that are
// defined when the first function of one is needed (`O.section`). And the usual
// case, requests that find room where nobody waits and end there, takes a
// short way (`calmly`): the same rules worked out for that case, or the long
// way if there is anything more to see to. `measure_the_scripts` has
// the times. (Redis functions would keep the text loaded, but need Redis 7 and
// another right for the user, and are gone after FLUSHALL.)
//
// Should the records not go together any more, since Redis evicted one of
// them to make room or somebody deleted it, the script that finds out fails,
// but not before it has the order forgotten (`guarded`): every gateway then
// starts over, where otherwise all would fail from there on.
//
// What a gateway has to say goes in one call when it is several things
// (`ORDER_EXCHANGE`), which costs half as much as one call for each.
//
// Who holds how much, held slots and live replicas are in the keys described
// above, so gateways with and without the order count the same slots. See
// `SlotKeys` for the keys the order adds and what removes them. They have no
// TTL for the reason above. Sorted sets with one score for all are read by
// the bytes of their members, never with Lua's `<` on text, which goes by the
// server's locale.
//
// KEYS and the first seven ARGV are the same for all (see
// `scripts/order_store.lua`). A refused call returns only a code: -4 the
// gateway is not live, -2 a live gateway takes no part in the order, -5 the
// gateway has to report what it runs first. The others return 1 and the reply
// (`answer` in `scripts/order_cluster.lua`). Last comes how long the script
// took, in µs.
// ---------------------------------------------------------------------------

macro_rules! order_script {
    ($($file:literal),+) => {
        concat!(
            include_str!("scripts/order_store.lua"),
            include_str!("scripts/order_rules.lua"),
            include_str!("scripts/order_cluster.lua"),
            "return O.guarded(function()\n",
            $(include_str!(concat!("scripts/order_", $file, ".lua"))),+,
            "end)\n",
        )
    };
}

/// Requests of one pool join the line, or are served at once.
pub const ORDER_ARRIVE: &str = order_script!("arrive");
/// A request ended, or a grant found nobody.
pub const ORDER_RELEASE: &str = order_script!("release");
/// The callers of waiting requests have gone.
pub const ORDER_LEAVE: &str = order_script!("leave");
/// What ended, who has gone and who came, in one call.
pub const ORDER_EXCHANGE: &str = order_script!("exchange");
/// Collect what is on offer.
pub const ORDER_POLL: &str = order_script!("poll");
/// A gateway starts over: it holds what it reports, and nothing of it waits.
pub const ORDER_RECONCILE: &str = order_script!("reconcile");
/// Start a pool's ledger from what one gateway knew.
pub const ORDER_SEED: &str = order_script!("seed");
/// What a pool's order knows. Read only.
pub const ORDER_USAGE: &str = order_script!("usage");
/// `REPLICA_HEARTBEAT` for a gateway that takes part in the order. While one
/// that does not is live it does the same as that. Returns the live count,
/// whether all take part, and what became of offers and lines.
pub const ORDER_HEARTBEAT: &str = order_script!("beat", "heartbeat");
/// `REPLICA_DEREGISTER` for a gateway that takes part. KEYS[8] is its view.
pub const ORDER_DEREGISTER: &str = order_script!("beat", "deregister");
