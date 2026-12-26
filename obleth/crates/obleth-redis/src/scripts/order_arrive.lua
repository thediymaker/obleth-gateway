local pool, cap, model_cap, floor_, global_cap, global_share, n = O.args('tnnnnnn')
local limits, waiters = { cap, model_cap, floor_, global_cap, global_share }, {}
local fields, running = {}, { 'g', 'p|' .. pool }
for i = 1, n do
  local w = {}
  w.id, w.line, w.age, w.cost, w.slots, w.group, w.group_weight, w.tenant, w.tenant_weight, w.tenant_cap,
    w.key, w.key_weight, w.key_cap, w.hold = O.args('nnnnntntnntnnt')
  w.of_tenant, w.of_key = 't|' .. pool .. '|' .. w.tenant, 'k|' .. pool .. '|' .. w.key
  waiters[i] = w
  O.push_new(fields, 'g' .. w.group)
  O.push_new(fields, 't' .. w.tenant)
  O.push_new(fields, 'k' .. w.key)
  O.push_new(running, w.of_tenant)
  O.push_new(running, w.of_key)
end
local refused = O.begin()
if refused then return { refused } end
local calm = not O.touched[1]
O.touch(pool)
O.prefetch(O.TOTALS, O.with_sibling(pool, running))
local p = O.pool_of(pool, fields)

-- The short way of one request that finds nobody waiting and room: `meta` and
-- `serve_now`, where every level is the clock, nobody is held and no key is in
-- line. False, with nothing changed, if there is more to it than that.
local function serve_at_once(w)
  local totals, other = O.TOTALS, O.sibling(pool)
  local used, room = O.count(totals, 'p|' .. pool), cap
  if other then room = max(cap - O.count(totals, 'n|' .. other), 0) end
  local tenant_runs, key_runs = O.count(totals, w.of_tenant), O.count(totals, w.of_key)
  if O.count(totals, 'g') >= global_cap or (used + w.slots > room and (used > 0 or room == 0))
    or (w.tenant_cap ~= 0 and tenant_runs >= w.tenant_cap) or (w.key_cap ~= 0 and key_runs >= w.key_cap) then
    return false
  end
  local w_g, w_t, w_k = max(w.group_weight, 1), max(w.tenant_weight, 1), max(w.key_weight, 1)
  local g, t, k = p and O.group(p, w.group), p and O.tenant(p, w.tenant), p and O.key_of(p, w.key)
  if g and g.w ~= w_g or t and (t.w ~= w_t or t.cap ~= w.tenant_cap or t.group ~= w.group)
    or k and (k.w ~= w_k or k.cap ~= w.key_cap or k.tenant ~= w.tenant)
    or not t and (k or tenant_runs > 0) or not k and key_runs > 0 then
    return false
  end
  -- Empty groups and idle keys the clocks may pass now.
  if p and p.empty > (g and g.kind == 'e' and 1 or 0) then return false end
  local clock, is_idle = t and t.clock or 0, k and k.seat == 'i'
  local began_k = k and (k.running > 0 and k.v or max(k.v, clock)) or clock
  if began_k > clock and t.idle > (is_idle and 1 or 0) then return false end
  -- In the slot that was held for it, or in line already, for another pool.
  local id, line = O.enc(w.id), string.format('%.0f', O.line_of(O.caller).line)
  if w.line ~= 0 or w.hold ~= '' and call('ZSCORE', O.HOLDS, w.hold)
    or call('ZRANGEBYLEX', O.ORDER .. 'waits:' .. O.caller .. '|' .. line, '[' .. id, '(' .. id .. '\255',
      'LIMIT', 0, 1)[1] then
    return false
  end

  if p then
    p.cap, p.model_cap, p.floor, p.global_cap, p.global_share = unpack(limits)
  else
    p = O.new_pool(pool, limits)
  end
  if not g then
    p.seq = p.seq + 1
    g = O.as_group(w.group, p.seq, w_g, p.clock_g, false, 0, 0, 0, 0, 0, 0, 0, 0, {}, {}, false)
    p.groups[w.group] = g
  end
  local clock_t = O.BY_GROUP and g.clock or p.clock
  if not t then
    p.seq, p.tenants_n, g.tenants = p.seq + 1, p.tenants_n + 1, g.tenants + 1
    t = O.as_tenant(w.tenant, p.seq, w.group, w_t, w.tenant_cap, clock_t, false, 0, 0, 0, 0, 0, 0, false)
    p.tenants[w.tenant] = t
  elseif t.quiet then
    t.quiet, p.quiet_n = false, p.quiet_n - 1
  end
  if not k then
    p.seq, t.keys = p.seq + 1, t.keys + 1
    k = O.as_key(w.key, p.seq, w.tenant, w_k, w.key_cap, clock, false, 0, 0, false, false)
    p.keys[w.key] = k
  elseif is_idle then
    O.move(p, k, false, 37)
    k.seat, t.idle = false, t.idle - 1
  end
  local began_g = g.running > 0 and g.v or max(g.v, p.clock_g)
  local began_t = t.running > 0 and t.v or max(t.v, clock_t)
  g.running, t.running, k.running = g.running + 1, t.running + 1, k.running + 1
  if g.running == 1 and w_g < p.slot_weight then w_g = p.slot_weight end
  if t.running == 1 and w_t < g.slot_weight then w_t = g.slot_weight end
  g.v, t.v, k.v = began_g + w.cost / w_g, began_t + w.cost / w_t, began_k + w.cost / w_k
  t.clock, p.clock_g = max(t.clock, began_k), max(p.clock_g, began_g)
  if O.BY_GROUP then g.clock = max(g.clock, began_t) else p.clock = max(p.clock, began_t) end
  if t.kind ~= 'b' then O.place(p, g, t, 'b', g.scope, w.tenant) end
  if g.kind ~= 'a' then O.place_g(p, g, 'a') end
  p.saved = { g, t, k }

  local mine, own = O.HELD .. O.caller, O.fields_of(pool, w.tenant, w.key)
  O.prefetch(mine, own)
  for i = 1, #own do
    local slots = i == 2 and w.slots or 1
    O.change(mine, own[i], slots)
    O.change(totals, own[i], slots)
  end
  O.grants[1] = { id = w.id, pool = pool, slots = w.slots, at = {
    ledger = p.ledger, group = w.group, tenant = w.tenant, key = w.key,
    seq_g = g.seq, seq_t = t.seq, seq_k = k.seq, w_g = w_g, w_t = w_t, w_k = w_k, cost = w.cost,
  } }
  O.told[1] = pool
  return true
end
if n == 1 and calm and O.is_calm(pool, p) and serve_at_once(waiters[1]) then
  local out = O.answer()
  O.flush()
  return out
end

O.define('rules')
O.define('placing')
O.define('arriving')
p = O.make_pool(pool, limits)
local line = O.line_of(O.caller).line
local here = O.waits_of(O.caller, line)

-- It waits in an old line still, and keeps its place under the new one.
local function join_again(w, ticket)
  local waiting = O.take_waiting(O.waits_of(O.caller, w.line), w.id)
  local at = O.pool_of(waiting.pool)
  local first_part = 'l' .. waiting.key .. O.place_of(waiting)
  local queue = O.part(at.index, 'l' .. waiting.key)
  O.take_out(queue, first_part .. O.ticket_text(O.caller, w.line, w.id))
  O.put_in(queue, first_part .. ticket)
  if waiting.hold ~= '' then O.set_ticket(waiting.hold, ticket) end
  O.put_waiting(here, w.id, waiting)
end
local function join(w)
  if O.offers_of(O.caller)[w.id] or O.waiting_at(here, w.id) then return end
  if w.line ~= 0 and O.waiting_at(O.waits_of(O.caller, w.line), w.id) then
    return join_again(w, O.ticket_text(O.caller, line, w.id))
  end

  local tenant_runs, key_runs = O.count(O.TOTALS, w.of_tenant), O.count(O.TOTALS, w.of_key)
  local t, k = O.meta(p, w)
  -- The slot held for its session never stopped counting.
  if w.hold ~= '' then O.define('holding') end
  if w.hold ~= '' and w.slots == 1 and O.held_until(w.hold)
    and O.count(O.HOLD .. w.hold, w.of_tenant) > 0 and O.count(O.HOLD .. w.hold, w.of_key) > 0 then
    local at = O.charge(p, t, k, w.cost, false)
    O.hold_until(w.hold, false)
    O.unlist_hold(pool, w.hold)
    O.hand_out(O.caller, w.id, pool, 1, at, O.HOLD .. w.hold)
    return
  end
  if p.waiting == 0 and O.count(O.TOTALS, 'g') < p.global_cap
    and (w.tenant_cap == 0 or tenant_runs < w.tenant_cap)
    and (w.key_cap == 0 or key_runs < w.key_cap) and O.fits(w.slots, O.room_of(p)) then
    O.hand_out(O.caller, w.id, pool, w.slots, O.serve_now(p, t, k, w.cost))
    return
  end

  p.arrivals = p.arrivals + 1
  local waiting = { pool = pool, key = w.key, arrival = max(now - w.age, 0), turn = p.arrivals,
    cost = w.cost, slots = w.slots, hold = w.hold }
  local ticket = O.ticket_text(O.caller, line, w.id)
  O.enqueue(p, k, O.place_of(waiting), ticket)
  if w.hold ~= '' then O.set_ticket(w.hold, ticket) end
  O.put_waiting(here, w.id, waiting)
end
for i = 1, n do join(waiters[i]) end
O.finish()
local out = O.answer()
O.flush()
return out
