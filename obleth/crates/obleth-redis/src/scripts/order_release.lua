local RATE_DECAY, FORGET_FINISHED = 0.995, 64
local pool, id, key, slots = O.args('tttn')
local at = {}
at.ledger, at.group, at.seq_g, at.tenant, at.seq_t, at.key, at.seq_k, at.w_g, at.w_t, at.w_k,
  at.cost = O.args('ntntntnnnnn')
-- `how`: 's' settle, 'p' pardon, 'u' undo
local how, held_ms, cost, hold_id, ttl, remember, arrived_ago, max_held, max_run = O.args('tnntnnnnn')
local refused = O.begin()
if refused then return { refused } end
local calm = not O.touched[1]
O.touch(pool)
local mine, own = O.HELD .. O.caller, O.fields_of(pool, id, key)
O.prefetch(O.TOTALS, O.with_sibling(pool, { unpack(own) }))
O.prefetch(mine, own)
local p = O.pool_of(pool, { 'g' .. at.group, 't' .. id, 'k' .. key })

-- What it is billed; nil for what it was charged, or nothing.
local function price()
  if how == 'u' then return end
  local r = O.price_of(pool)
  O.priced = pool
  r[5] = now
  r[3] = r[3] * RATE_DECAY + held_ms
  r[4] = r[4] * RATE_DECAY + 1
  local ms = held_ms * slots
  if how ~= 's' or not (cost > 0 and ms > 0) then return end
  r[1] = r[1] * RATE_DECAY + cost
  r[2] = r[2] * RATE_DECAY + ms
  return ms * r[1] / r[2]
end
local bill = price()

-- The short way of a request that ends where nobody waits: `settle_bill` and
-- `recount_one`, where every level is the clock, nobody is held and no key is
-- in line. False, with nothing changed, if there is more to it than that.
local function end_at_once()
  local totals, g, t, k = O.TOTALS, O.group(p, at.group), O.tenant(p, id), O.key_of(p, key)
  if hold_id ~= '' or how == 'u' or at.ledger ~= p.ledger or at.tenant ~= id or at.key ~= key
    or not (g and t and k) or g.seq ~= at.seq_g or t.seq ~= at.seq_t or k.seq ~= at.seq_k
    or t.group ~= at.group or t.quiet or k.tenant ~= id or k.seat then
    return false
  end
  for i = 1, #own do
    local n = i == 2 and slots or 1
    if O.count(mine, own[i]) < n or O.count(totals, own[i]) < n then return false end
  end
  local delta = bill and bill - at.cost
  local v_g, v_t, v_k = g.v, t.v, k.v
  if bill then v_g, v_t, v_k = v_g + delta / at.w_g, v_t + delta / at.w_t, v_k + delta / at.w_k end
  local t_runs, k_runs = O.count(totals, own[3]) - 1, O.count(totals, own[4]) - 1
  local is_idle, is_quiet, clock_t = k_runs == 0 and v_k > t.clock, false, O.BY_GROUP and g.clock or p.clock
  -- With nothing waiting or running nobody is ahead of anyone.
  local is_last = O.count(totals, own[2]) == slots
  if is_idle and t.idle >= MAX_IDLE_KEYS and not is_last then return false end
  if t_runs == 0 and not is_last then
    is_quiet = v_t > clock_t and (O.BY_GROUP and g or p)[O.BY_GROUP and 'tenants' or 'tenants_n'] > 1
    if k_runs > 0 or t.idle ~= t.keys - 1 or is_quiet and p.quiet_n >= MAX_QUIET
      or not is_quiet and t.idle > 0 then
      return false
    end
  end

  for i = 1, #own do
    local n = i == 2 and slots or 1
    O.change(mine, own[i], -n)
    O.change(totals, own[i], -n)
  end
  O.told[1] = pool
  if is_last then
    O.pools[pool], O.dropped = false, { [pool] = true }
    O.change(totals, 'wa|' .. pool, -O.count(totals, 'wa|' .. pool))
    return true
  end
  g.running = g.running + t_runs - t.running
  g.v, t.v, k.v, t.running, k.running = v_g, v_t, v_k, t_runs, k_runs
  p.saved = { g, t, k }
  if t_runs == 0 and not is_quiet then
    t.gone, k.gone, p.tenants[id], p.keys[key] = true, true, false, false
    p.tenants_n, g.tenants = p.tenants_n - 1, g.tenants - 1
    O.place(p, g, t, false, g.scope, id)
    if g.tenants == 0 and g.v <= p.clock_g then
      O.place_g(p, g, false)
      g.gone, p.groups[at.group] = true, false
      return true
    end
  else
    if is_idle then
      k.seat, t.idle = 'i', t.idle + 1
      O.move(p, k, 'i' .. id .. O.enc(v_k) .. key, 37)
    elseif k_runs == 0 then
      k.gone, p.keys[key], t.keys = true, false, t.keys - 1
    end
    if is_quiet then t.quiet, p.quiet_n = true, p.quiet_n + 1 end
    if is_quiet then O.place(p, g, t, 'q', g.scope, id) end
  end
  if g.running == 0 or g.tenants == 0 then O.place_g(p, g, g.running > 0 and 'a' or g.tenants == 0 and 'e') end
  return true
end
if calm and p and O.is_calm(pool, p) and end_at_once() then
  local out = O.answer()
  O.flush()
  return out
end

O.define('rules')
O.define('ending')
if how == 'u' then
  if p then O.settle_bill(p, at, -at.cost) end
elseif bill and p and not O.settle_bill(p, at, bill - at.cost) then
  O.bill_now(p, id, key, bill)
end

-- The session's next step waits already: it goes on in this slot.
local function pass_to_next()
  local ticket = O.ticket_of(hold_id)
  if not ticket then return false end
  local gateway, line, n = O.ticket_parts(ticket)
  local l = O.line_of(gateway)
  if not l or l.line ~= line then return false end
  local of = O.waits_of(gateway, line)
  local w = O.waiting_at(of, n)
  if not w or w.pool ~= pool or w.key ~= key or w.slots ~= 1 then return false end
  if gateway ~= O.caller and not O.reachable(gateway) then return false end
  local k = O.key_of(p, key)
  if k.tenant ~= id then return false end
  O.take_waiting(of, n)
  O.forget_ticket(w.hold, ticket)
  O.hand_out(gateway, n, pool, 1, O.serve(p, k, O.place_of(w), ticket, w.cost, true), mine)
  return true
end

-- Keep the slot of a session's finished step for the next one: give it to
-- that one if it waits already, else hold it.
local function pass_on()
  if hold_id == '' or slots ~= 1 then return false end
  O.define('holding')
  local since = max(now - remember, 0)
  local old = call('ZRANGEBYSCORE', O.RECENT, '-inf', since, 'LIMIT', 0, FORGET_FINISHED)
  local finished = tonumber(call('ZSCORE', O.RECENT, hold_id))
  if #old > 0 then
    O.later('ZREM', O.RECENT, unpack(old))
    O.prefetch(O.CHAIN, old)
    for i = 1, #old do O.set_count(O.CHAIN, old[i], 0) end
  end
  O.later('ZADD', O.RECENT, now, hold_id)
  if finished and finished <= since then finished = nil end
  local chained = finished and max(now - arrived_ago, 0) <= finished + ttl
  local run = finished and O.count(O.CHAIN, hold_id) or 0
  local waited = (p and p.waiting > 0) or O.shared.ceiling[1][1] or O.shared.ceiling[2][1]
  local starving = O.count(O.TOTALS, 'wa|' .. pool)
  if starving <= now then O.set_count(O.TOTALS, 'wa|' .. pool, 0) end
  local held = 'h|' .. pool
  local can = chained and starving <= now and (not waited or run < max(max_run, 1))
    and O.count(O.TOTALS, held) < max_held and not O.held_until(hold_id)
  for i = 1, #own do can = can and O.count(mine, own[i]) > 0 end
  if not can then
    O.set_count(O.CHAIN, hold_id, 0)
    return false
  end
  O.set_count(O.CHAIN, hold_id, waited and run + 1 or 0)
  if pass_to_next() then return true end
  O.pass(mine, O.HOLD .. hold_id, own, 1)
  O.add(O.HOLD .. hold_id, held, 1)
  O.hold_until(hold_id, now + ttl)
  O.later('ZADD', O.HOLDS .. ':' .. pool, now + ttl, hold_id)
  return true
end

if not pass_on() then
  O.pass(mine, false, own, slots)
  if p then O.recount_one(p, id, key) end
end
O.finish()
local out = O.answer()
O.flush()
return out
