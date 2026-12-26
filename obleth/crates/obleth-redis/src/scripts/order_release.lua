local pool, id, key, slots = O.text(), O.text(), O.text(), O.number()
local at = { ledger = O.number(), group = O.text(), seq_g = O.number(), tenant = O.text(), seq_t = O.number(),
  key = O.text(), seq_k = O.number(), w_g = O.number(), w_t = O.number(), w_k = O.number(), cost = O.number() }
-- 's' settle, 'p' pardon, 'u' undo
local how, held_ms, cost = O.text(), O.number(), O.number()
local hold = { id = O.text(), ttl = O.number(), remember = O.number(), arrived_ago = O.number(),
  max_held = O.number(), max_run = O.number() }
local refused = O.begin()
if refused then return { refused } end
O.touch(pool)
local of_tenant, of_key = 't|' .. pool .. '|' .. id, 'k|' .. pool .. '|' .. key
O.prefetch(O.TOTALS, O.with_sibling(pool, { 'g', 'p|' .. pool, of_tenant, of_key }))
O.prefetch(O.HELD .. O.caller, { 'g', 'p|' .. pool, of_tenant, of_key })
local p = O.pool_of(pool, { 'g' .. at.group, 't' .. id, 'k' .. key })

local function settle()
  if how == 'u' then
    if p then O.settle_bill(p, at, -at.cost) end
    return
  end
  local r = O.price_of(pool)
  O.prices_changed[pool] = true
  r[5] = now
  r[3] = r[3] * O.RATE_DECAY + held_ms
  r[4] = r[4] * O.RATE_DECAY + 1
  local ms = held_ms * slots
  if how ~= 's' or not (cost > 0 and ms > 0) then return end
  r[1] = r[1] * O.RATE_DECAY + cost
  r[2] = r[2] * O.RATE_DECAY + ms
  local bill = ms * r[1] / r[2]
  if p and not O.settle_bill(p, at, bill - at.cost) then O.bill_now(p, id, key, bill) end
end

-- The session's next step waits already: it goes on in this slot.
local function pass_to_next()
  local ticket = O.ticket_of(hold.id)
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
  O.hand_out(gateway, n, pool, 1, O.serve(p, k, O.place_of(w), ticket, w.cost, true),
    O.HELD .. O.caller)
  return true
end

-- Keep the slot of a session's finished step for the next one: give it to
-- that one if it waits already, else hold it.
local function pass_on()
  if hold.id == '' or slots ~= 1 then return false end
  local since = max(now - hold.remember, 0)
  local old = call('ZRANGEBYSCORE', O.RECENT, '-inf', since, 'LIMIT', 0, O.FORGET_FINISHED)
  local finished = tonumber(call('ZSCORE', O.RECENT, hold.id))
  if #old > 0 then
    O.later('ZREM', O.RECENT, unpack(old))
    O.prefetch(O.CHAIN, old)
    for i = 1, #old do O.set_count(O.CHAIN, old[i], 0) end
  end
  O.later('ZADD', O.RECENT, now, hold.id)
  if finished and finished <= since then finished = nil end
  local chained = finished and max(now - hold.arrived_ago, 0) <= finished + hold.ttl
  local run = finished and O.count(O.CHAIN, hold.id) or 0
  local waited = (p and p.waiting > 0) or O.shared.ceiling[1][1] or O.shared.ceiling[2][1]
  local starving = O.count(O.TOTALS, 'wa|' .. pool)
  if starving <= now then O.set_count(O.TOTALS, 'wa|' .. pool, 0) end
  local slot, held = O.taken(pool, id, key, 1), 'h|' .. pool
  local can = chained and starving <= now and (not waited or run < max(hold.max_run, 1))
    and O.count(O.TOTALS, held) < hold.max_held and not O.held_until(hold.id)
  for _, f in ipairs(slot) do can = can and O.count(O.HELD .. O.caller, f[1]) > 0 end
  if not can then
    O.set_count(O.CHAIN, hold.id, 0)
    return false
  end
  O.set_count(O.CHAIN, hold.id, waited and run + 1 or 0)
  if pass_to_next() then return true end
  for _, f in ipairs(slot) do
    O.free(O.HELD .. O.caller, f[1], 1)
    O.add(O.HOLD .. hold.id, f[1], 1)
  end
  O.add(O.HOLD .. hold.id, held, 1)
  O.hold_until(hold.id, now + hold.ttl)
  O.later('ZADD', O.HOLDS .. ':' .. pool, now + hold.ttl, hold.id)
  return true
end

settle()
if not pass_on() then
  for _, f in ipairs(O.taken(pool, id, key, slots)) do O.free(O.HELD .. O.caller, f[1], f[2]) end
  O.recount_in(pool, { id }, { key })
end
O.finish()
local out = O.answer()
O.flush()
return out
