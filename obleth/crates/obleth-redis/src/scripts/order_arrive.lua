local pool, limits = O.text(), O.read_limits()
local waiters = {}
for i = 1, O.number() do
  waiters[i] = { id = O.number(), line = O.number(), age = O.number(), cost = O.number(), slots = O.number(),
    group = O.text(), group_weight = O.number(), tenant = O.text(), tenant_weight = O.number(),
    tenant_cap = O.number(), key = O.text(), key_weight = O.number(), key_cap = O.number(), hold = O.text() }
end
local fields, running = {}, { 'g', 'p|' .. pool }
for _, w in ipairs(waiters) do
  for _, field in ipairs({ 'g' .. w.group, 't' .. w.tenant, 'k' .. w.key }) do O.push_new(fields, field) end
  O.push_new(running, 't|' .. pool .. '|' .. w.tenant)
  O.push_new(running, 'k|' .. pool .. '|' .. w.key)
end
local refused = O.begin()
if refused then return { refused } end
O.touch(pool)
O.prefetch(O.TOTALS, O.with_sibling(pool, running))
local p = O.make_pool(pool, limits, fields)

local function join(w)
  local line = O.line_of(O.caller).line
  local here = O.waits_of(O.caller, line)
  if O.offers_of(O.caller)[w.id] or O.waiting_at(here, w.id) then return end
  local ticket = O.ticket_text(O.caller, line, w.id)
  if w.line ~= 0 and O.waiting_at(O.waits_of(O.caller, w.line), w.id) then
    -- It waits in an old line still, and keeps its place under the new one.
    local waiting = O.take_waiting(O.waits_of(O.caller, w.line), w.id)
    local at = O.pool_of(waiting.pool)
    local first_part = 'l' .. waiting.key .. O.place_of(waiting)
    local queue = O.part(at.index, 'l' .. waiting.key)
    O.take_out(queue, first_part .. O.ticket_text(O.caller, w.line, w.id))
    O.put_in(queue, first_part .. ticket)
    if waiting.hold ~= '' then O.set_ticket(waiting.hold, ticket) end
    O.put_waiting(here, w.id, waiting)
    return
  end

  local of_tenant, of_key = 't|' .. pool .. '|' .. w.tenant, 'k|' .. pool .. '|' .. w.key
  local tenant_runs, key_runs = O.count(O.TOTALS, of_tenant), O.count(O.TOTALS, of_key)
  local t, k = O.meta(p, w)
  -- The slot held for its session never stopped counting.
  if w.hold ~= '' and w.slots == 1 and O.held_until(w.hold)
    and O.count(O.HOLD .. w.hold, of_tenant) > 0 and O.count(O.HOLD .. w.hold, of_key) > 0 then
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
  O.enqueue(p, k, O.place_of(waiting), ticket)
  if w.hold ~= '' then O.set_ticket(w.hold, ticket) end
  O.put_waiting(here, w.id, waiting)
end
for _, w in ipairs(waiters) do join(w) end
O.finish()
local out = O.answer()
O.flush()
return out
