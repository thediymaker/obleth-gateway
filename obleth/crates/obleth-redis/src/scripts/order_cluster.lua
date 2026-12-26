-- One order for every gateway: `ClusterOrder` in obleth-fairshare's
-- cluster.rs, step by step, whose text says why.
--
-- Beside the pools (see above), under the order's prefix:
--   lines (KEYS[7])     `@<gateway>` its line, `#` what is one for all
--   waits:<gw>|<line>   its waiting requests, by its own number for them
--   offers:<gw>         slots it is to collect, by the same number
--   tickets             which waiting request a session's held slot is for
--   pools               the pools that have an order
--   prices              what a pool's requests cost and how long they run
--   poke:<gw>           the channel that says that something is on offer
O.OFFER_MS, O.SEEN_MS, O.STRIKE_MS, O.MAX_MUTE_MS = 250, 300, 10000, 4000
O.GRANTS, O.DROPS, O.SWEEP, O.EXPIRED, O.FORGET_FINISHED = 8, 16, 16, 16, 64
O.CEILING_TURNS, O.ROUNDS = 32, 4
O.POOLS_PER_BEAT, O.QUIET_PER_BEAT = 32, 512
O.RATE_DECAY = 0.995
O.NOT_LIVE, O.OLD_GATEWAY, O.START_OVER = -4, -2, -5

function O.unpack_shared(s)
  local x = {}
  if s then
    x.turns, x.ledger, x.mixed, x.algorithm, x.due, x.ceiling, x.behind, x.voided, x.beat_at = unpack_all(s)
  else
    x.turns, x.ledger, x.mixed, x.algorithm = 0, 0, false, false
    x.due, x.ceiling, x.behind, x.voided, x.beat_at = {}, { {}, {} }, {}, {}, ''
  end
  return x
end
function O.pack_shared()
  return pack(O.shared.turns, O.shared.ledger, O.shared.mixed, O.shared.algorithm, O.shared.due,
    O.shared.ceiling, O.shared.behind, O.shared.voided, O.shared.beat_at)
end

O.lines = {}
-- `s`: its record, if that was read already.
function O.line_of(gateway, s)
  local l = O.lines[gateway]
  if l == nil then
    if s == nil then s = call('HGET', O.LINES, '@' .. gateway) end
    l = false
    if s then
      l = {}
      l.epoch, l.line, l.seen, l.strikes, l.struck, l.muted = unpack_all(s)
    end
    O.lines[gateway] = l
  end
  return l
end

-- The call on its way.
O.caller = false
O.grants, O.pokes, O.touched, O.told = {}, {}, {}, {}
O.grants_left, O.drops_left, O.more = O.GRANTS, O.DROPS, false

function O.push_new(list, item)
  for i = 1, #list do
    if list[i] == item then return end
  end
  list[#list + 1] = item
end
function O.touch(pool) O.push_new(O.touched, pool) end
function O.is_background(pool) return sub(pool, 1, 2) == 'b:' end
function O.sibling(pool)
  local kind = sub(pool, 1, 2)
  if kind == 'm:' then return 'b:' .. sub(pool, 3) end
  if kind == 'b:' then return 'm:' .. sub(pool, 3) end
end
-- With the counts of the model's other pool that `pool`'s room depends on.
function O.with_sibling(pool, fields)
  local other = O.sibling(pool)
  if other then
    fields[#fields + 1] = 'p|' .. other
    fields[#fields + 1] = 'n|' .. (O.is_background(pool) and pool or other)
  end
  return fields
end

-- ---- who holds how much

function O.taken(pool, id, key, slots)
  local fields = { { 'g', 1 }, { 'p|' .. pool, slots }, { 't|' .. pool .. '|' .. id, 1 },
    { 'k|' .. pool .. '|' .. key, 1 } }
  if O.is_background(pool) then fields[5] = { 'n|' .. pool, 1 } end
  return fields
end
function O.add(owner, field, n)
  O.change(owner, field, n)
  O.change(O.TOTALS, field, n)
end
function O.free(owner, field, n)
  n = min(n, O.count(owner, field))
  if n > 0 then O.add(owner, field, -n) end
end
-- Free everything `owner` holds; what it was.
function O.reclaim(owner)
  local held = O.counts_of(owner)
  for field, n in pairs(held) do O.add(owner, field, -n) end
  return held
end

-- Until when slots are held, by hold id: false for not at all.
O.holds, O.holds_changed = {}, {}
function O.held_until(id)
  if O.holds[id] == nil then O.holds[id] = tonumber(call('ZSCORE', O.HOLDS, id)) or false end
  return O.holds[id]
end
function O.hold_until(id, at)
  O.holds[id] = at
  O.holds_changed[id] = true
end
function O.unlist_hold(pool, id) O.later('ZREM', O.HOLDS .. ':' .. pool, id) end

-- Which request a session's held slot is for: `<line>|<id>|<gateway>`.
O.tickets, O.tickets_changed = {}, {}
function O.ticket_text(gateway, line, id) return string.format('%.0f|%.0f|', line, id) .. gateway end
function O.ticket_parts(ticket)
  local line, id, gateway = string.match(ticket, '^(%d+)|(%d+)|(.*)$')
  return gateway, tonumber(line), tonumber(id)
end
function O.set_ticket(hold, ticket)
  O.tickets[hold] = ticket
  O.tickets_changed[hold] = true
end
function O.ticket_of(hold)
  if O.tickets[hold] == nil then O.tickets[hold] = call('HGET', O.ORDER .. 'tickets', hold) end
  return O.tickets[hold]
end
function O.forget_ticket(hold, ticket)
  if hold ~= '' and O.ticket_of(hold) == ticket then O.set_ticket(hold, false) end
end

-- ---- requests in line

O.waits = {}
function O.waits_of(gateway, line)
  local key = O.ORDER .. 'waits:' .. gateway .. '|' .. string.format('%.0f', line)
  local w = O.waits[key]
  if not w then
    w = { key = key, known = {}, add = {}, del = {}, gone = 0 }
    O.waits[key] = w
  end
  return w
end
function O.read_waiting(s)
  local w = { stored = s }
  w.pool, w.key, w.arrival, w.turn, w.cost, w.slots, w.hold = unpack_all(sub(s, 9))
  return w
end
function O.waiting_at(of, id)
  local w = of.known[id]
  if w == nil then
    local at = O.enc(id)
    local found = call('ZRANGEBYLEX', of.key, '[' .. at, '(' .. at .. '\255', 'LIMIT', 0, 1)
    w = found[1] and O.read_waiting(found[1]) or false
    of.known[id] = w
  end
  return w
end
function O.take_waiting(of, id)
  local w = O.waiting_at(of, id)
  of.known[id] = false
  if of.add[id] then
    of.add[id] = nil
  else
    of.del[#of.del + 1] = w.stored
    of.gone = of.gone + 1
  end
  return w
end
function O.put_waiting(of, id, w)
  of.known[id] = w
  of.add[id] = w
end
-- The lowest `n` numbers that wait there.
function O.lowest_of(of, n)
  local ids = {}
  for _, s in ipairs(call('ZRANGEBYLEX', of.key, '-', '+', 'LIMIT', 0, n + of.gone)) do
    local id = O.dec(s, 1)
    if of.known[id] == nil then of.known[id] = O.read_waiting(s) end
    if of.known[id] and not of.add[id] then ids[#ids + 1] = id end
  end
  for id in pairs(of.add) do ids[#ids + 1] = id end
  table.sort(ids)
  for i = #ids, n + 1, -1 do ids[i] = nil end
  return ids
end
function O.place_of(w) return O.enc(w.arrival) .. O.enc(w.turn) end

-- Take a request out of its line, if it is there.
function O.drop_place(gateway, line, id)
  local of = O.waits_of(gateway, line)
  if not O.waiting_at(of, id) then return end
  local w, ticket = O.take_waiting(of, id), O.ticket_text(gateway, line, id)
  O.forget_ticket(w.hold, ticket)
  local p = O.pool_of(w.pool)
  O.leave(p, O.key_of(p, w.key), O.place_of(w), ticket)
  return w.pool
end

-- ---- offers

O.offers, O.offers_changed = {}, {}
function O.offers_of(gateway)
  local o = O.offers[gateway]
  if not o then
    o = {}
    local found = call('HGETALL', O.ORDER .. 'offers:' .. gateway)
    for i = 1, #found, 2 do
      local g, at = { id = tonumber(found[i]) }, {}
      g.turn, g.pool, g.slots, at.ledger, at.group, at.tenant, at.key, at.seq_g, at.seq_t, at.seq_k,
        at.w_g, at.w_t, at.w_k, at.cost = unpack_all(found[i + 1])
      g.at = at
      o[g.id] = g
    end
    O.offers[gateway] = o
  end
  return o
end
function O.set_offer(gateway, id, grant)
  O.offers_of(gateway)[id] = grant
  O.offers_changed[gateway] = O.offers_changed[gateway] or {}
  O.offers_changed[gateway][id] = true
end
function O.by_turn(a, b) return a.turn < b.turn end
-- For a new line or offer, higher than all before. By the clock, so that a
-- server that lost everything does not name a line like one some gateway
-- still believes its requests to stand in.
function O.next_number()
  O.shared.turns = max(O.now_us, O.shared.turns + 1)
  return O.shared.turns
end
function O.offers_in_turn(gateway)
  local list = {}
  for _, g in pairs(O.offers_of(gateway)) do list[#list + 1] = g end
  table.sort(list, O.by_turn)
  return list
end
function O.offer_id(gateway, id) return 'offer:' .. gateway .. string.format('|%.0f', id) end

-- Give a slot that has been billed. `counted`: whose it was, for one that
-- never stopped counting.
function O.hand_out(to, id, pool, slots, at, counted)
  local direct, offer = to == O.caller, false
  local owner = O.HELD .. to
  if not direct then
    offer = O.offer_id(to, id)
    owner = O.HOLD .. offer
  end
  if counted ~= owner then
    local own = { 't|' .. pool .. '|' .. at.tenant, 'k|' .. pool .. '|' .. at.key }
    O.prefetch(O.TOTALS, own)
    if direct then O.prefetch(owner, own) end
    for _, f in ipairs(O.taken(pool, at.tenant, at.key, slots)) do
      if counted then O.free(counted, f[1], f[2]) end
      O.add(owner, f[1], f[2])
    end
    -- The count of held slots, where it was one.
    if counted then O.free(counted, 'h|' .. pool, 1) end
  end
  local grant = { id = id, pool = pool, slots = slots, at = at }
  if direct then
    O.grants[#O.grants + 1] = grant
    return
  end
  grant.turn = O.next_number()
  O.hold_until(offer, now + O.OFFER_MS)
  O.pokes[to] = true
  O.set_offer(to, id, grant)
end

function O.recount_in(pool, ids, keys)
  local p = O.pool_of(pool)
  if p then O.recount(p, ids, keys) end
end

-- An offer is not collected: its bill is undone and its slot free.
function O.take_back(gateway, id)
  local grant, hold = O.offers_of(gateway)[id], O.offer_id(gateway, id)
  O.set_offer(gateway, id, nil)
  O.hold_until(hold, false)
  O.reclaim(O.HOLD .. hold)
  local p = O.pool_of(grant.pool)
  if p then O.settle_bill(p, grant.at, -grant.at.cost) end
  O.recount_in(grant.pool, { grant.at.tenant }, { grant.at.key })
  O.touch(grant.pool)
end

-- Nothing `gateway` has in line or on offer counts any more. `lapsed`: it
-- left an offer lying.
function O.void(gateway, lapsed)
  local l, line = O.line_of(gateway), O.next_number()
  if l then
    O.shared.voided[#O.shared.voided + 1] = { gateway, l.line }
    l.line = line
    if lapsed then
      l.strikes = (l.strikes > 0 and now <= l.struck + O.STRIKE_MS) and l.strikes + 1 or 1
      l.struck = now
      l.muted = now + (l.strikes == 1 and 0 or min(125 * 2 ^ min(l.strikes, 6), O.MAX_MUTE_MS))
    end
  else
    O.lines[gateway] = { epoch = 0, line = line, seen = 0, strikes = 0, struck = 0, muted = 0 }
  end
  for _, g in ipairs(O.offers_in_turn(gateway)) do O.take_back(gateway, g.id) end
end

-- Free a slot held for a session.
function O.free_hold(id)
  O.hold_until(id, false)
  local pool, ids, keys = nil, {}, {}
  local freed = O.reclaim(O.HOLD .. id)
  for field in pairs(freed) do
    local kind = sub(field, 1, 2)
    if kind == 'p|' then pool = sub(field, 3) end
    if kind == 'h|' then O.unlist_hold(sub(field, 3), id) end
  end
  if not pool then return end
  for field in pairs(freed) do
    for kind, list in pairs({ ['t|'] = ids, ['k|'] = keys }) do
      local of = kind .. pool .. '|'
      if sub(field, 1, #of) == of then list[#list + 1] = sub(field, #of + 1) end
    end
  end
  O.recount_in(pool, ids, keys)
  O.touch(pool)
end

-- Held slots that ran out are freed, and offers taken back with everything
-- else of the gateway that left them.
function O.expire()
  local due = call('ZRANGEBYSCORE', O.HOLDS, '-inf', now, 'LIMIT', 0, O.EXPIRED + 1)
  if #due > O.EXPIRED then
    due[#due] = nil
    O.more = true
  end
  for _, id in ipairs(due) do
    if O.held_until(id) then
      local gateway, n = string.match(id, '^offer:(.*)|(%d+)$')
      if gateway and O.offers_of(gateway)[tonumber(n)] then O.void(gateway, true) else O.free_hold(id) end
    end
  end
end

function O.sweep()
  local left = O.SWEEP
  while O.shared.voided[1] do
    local gateway, line = unpack(O.shared.voided[1])
    local of = O.waits_of(gateway, line)
    local ids = O.lowest_of(of, left)
    for i = 1, #ids do O.touch(O.drop_place(gateway, line, ids[i])) end
    left = left - #ids
    if O.lowest_of(of, 1)[1] then return end
    table.remove(O.shared.voided, 1)
  end
end

function O.collect()
  local list = O.offers_in_turn(O.caller)
  if #list == 0 then return end
  for _, g in ipairs(list) do
    local id = O.offer_id(O.caller, g.id)
    O.set_offer(O.caller, g.id, nil)
    O.hold_until(id, false)
    for field, n in pairs(O.reclaim(O.HOLD .. id)) do O.add(O.HELD .. O.caller, field, n) end
    O.grants[#O.grants + 1] = g
  end
  O.line_of(O.caller).strikes = 0
end

-- ---- serving

-- Until when gateways are live, as far as known here, and pools whose order
-- is over.
O.live_until, O.dropped = {}, {}
function O.is_live(gateway)
  if O.live_until[gateway] == nil then
    O.live_until[gateway] = tonumber(call('ZSCORE', O.REPLICAS, gateway)) or 0
  end
  return O.live_until[gateway] > now
end
function O.channel_of(gateway) return O.ORDER .. 'poke:' .. gateway end
-- Whether an offer to `gateway` has a chance to be collected.
function O.reachable(gateway)
  return O.is_live(gateway)
    and (O.line_of(gateway).seen + O.SEEN_MS >= now
      or call('PUBSUB', 'NUMSUB', O.channel_of(gateway))[2] > 0)
end
function O.waits_in(pool)
  local p = O.pool_of(pool)
  return p and p.waiting > 0
end

-- Whether the background pool would go on to fill its floor with the request
-- it serves next.
function O.next_fits_floor(pool)
  local used, p = O.count(O.TOTALS, 'p|' .. pool), O.pool_of(pool)
  if not p or used >= p.floor then return false end
  local k = O.next_of(p, p.floor)
  if not k then return false end
  local _, ticket = O.head(p, k)
  local gateway, line, id = O.ticket_parts(ticket)
  return used + O.waiting_at(O.waits_of(gateway, line), id).slots <= p.floor
end
-- What the pool may fill now, whether a request too big for that may have
-- the pool to itself, and what is taken.
function O.room_of(p)
  local pool, used = p.name, O.count(O.TOTALS, 'p|' .. p.name)
  local other = O.sibling(pool)
  if not other then return p.cap, true, used end
  if not O.is_background(pool) then
    local reserved = O.count(O.TOTALS, 'n|' .. other)
    if used + reserved < p.cap and O.next_fits_floor(other) then reserved = reserved + 1 end
    return max(p.cap - reserved, 0), true, used
  end
  local interactive = O.count(O.TOTALS, 'p|' .. other)
  local least = O.count(O.TOTALS, 'n|' .. pool) + interactive < p.model_cap and p.floor or 0
  if O.waits_in(other) or O.shared.ceiling[1][1] then return max(used, least), false, used end
  local global = max(p.global_share - O.count(O.TOTALS, 'g'), 0)
  return max(min(max(p.cap - interactive, 0), used + global), least), true, used
end
function O.fits(slots, room, alone, used)
  return used + slots <= room or (alone and used == 0 and room > 0)
end

function O.wait_for_ceiling(pool) O.push_new(O.shared.ceiling[O.is_background(pool) and 2 or 1], pool) end
function O.leave_ceiling(pool)
  for i = 1, 2 do
    local list, kept = O.shared.ceiling[i], {}
    for j = 1, #list do
      if list[j] ~= pool then kept[#kept + 1] = list[j] end
    end
    O.shared.ceiling[i] = kept
  end
end
-- The pool whose turn it is below its ceiling.
function O.next_at_ceiling()
  local running = O.count(O.TOTALS, 'g')
  for i = 1, 2 do
    for _, pool in ipairs(O.shared.ceiling[i]) do
      local p = O.pool_of(pool)
      if not p or running < p.global_cap then return pool end
    end
  end
end
function O.leave_for_later(pool)
  O.push_new(O.shared.due, pool)
  O.more = true
end

-- Whether other models' work is what keeps the background pool from its next
-- slot. Nothing that ends there touches the pool, so it is noted when to look
-- again: with fewer than so many requests running, and no interactive pool at
-- the ceiling.
function O.note_if_behind(p)
  local pool = p.name
  if not O.is_background(pool) then return end
  local other, running, below = O.sibling(pool), O.count(O.TOTALS, 'g'), p.global_share
  if O.waits_in(other) then return end
  if not O.shared.ceiling[1][1] then
    local room = max(p.cap - O.count(O.TOTALS, 'p|' .. other), 0)
    if O.count(O.TOTALS, 'p|' .. pool) + max(below - running, 0) >= room then return end
    below = min(below, running)
  end
  O.shared.behind[#O.shared.behind + 1] = { pool, below }
end
function O.no_longer_behind(pool)
  for i = #O.shared.behind, 1, -1 do
    if O.shared.behind[i][1] == pool then table.remove(O.shared.behind, i) end
  end
end
function O.touch_those_behind()
  if not O.shared.behind[1] or O.shared.ceiling[1][1] then return end
  local running = O.count(O.TOTALS, 'g')
  for _, b in ipairs(O.shared.behind) do
    if running < b[2] then O.touch(b[1]) end
  end
end

-- Serve who is next while there is room, at most `most` of them (nil: no
-- end). How many got a slot.
function O.serve_pool(pool, most)
  local served, p = 0, O.pool_of(pool)
  O.no_longer_behind(pool)
  while p and p.waiting > 0 do
    if served == most then return served end
    if O.grants_left == 0 then
      O.leave_for_later(pool)
      return served
    end
    local running = O.count(O.TOTALS, 'g')
    if running >= p.global_cap then
      O.wait_for_ceiling(pool)
      return served
    end
    local room, alone, used = O.room_of(p)
    if not O.fits(1, room, alone, used) then
      O.note_if_behind(p)
      return served
    end
    local k = O.pick(p, min(room, used + p.global_cap - running))
    if not k then return served end
    local place, ticket = O.head(p, k)
    local gateway, line, id = O.ticket_parts(ticket)
    local l = O.line_of(gateway)
    if not l or l.line ~= line then
      if O.drops_left == 0 then
        O.leave_for_later(pool)
        return served
      end
      O.drops_left = O.drops_left - 1
      O.drop_place(gateway, line, id)
      -- Interactive work left a slot free for this one.
      local other = O.is_background(pool) and O.sibling(pool)
      if other and O.waits_in(other) then O.touch(other) end
    elseif gateway ~= O.caller and not O.reachable(gateway) then
      O.grants_left = O.grants_left - 1
      O.void(gateway, false)
    else
      local of = O.waits_of(gateway, line)
      -- It waits for all its slots rather than let smaller ones past.
      if not O.fits(O.waiting_at(of, id).slots, room, alone, used) then
        O.note_if_behind(p)
        return served
      end
      local w = O.take_waiting(of, id)
      O.forget_ticket(w.hold, ticket)
      O.hand_out(gateway, id, pool, w.slots, O.serve(p, k, place, ticket, w.cost))
      O.grants_left = O.grants_left - 1
      served = served + 1
    end
  end
  O.leave_ceiling(pool)
  return served
end

-- With nothing waiting or running nobody is ahead of anyone.
function O.drop_if_idle(pool)
  if not O.waits_in(pool) and O.count(O.TOTALS, 'p|' .. pool) == 0 and O.pool_of(pool) then
    O.pools[pool] = false
    O.dropped[pool] = true
    O.set_count(O.TOTALS, 'wa|' .. pool, 0)
    O.no_longer_behind(pool)
  end
end

-- Serve the pools something was freed in, and those left over.
function O.serve_touched()
  local todo, names = {}, O.touched
  O.touched = {}
  for _, pool in ipairs(O.shared.due) do O.push_new(names, pool) end
  O.shared.due = {}
  for _, pool in ipairs(names) do
    local other = O.sibling(pool)
    -- Interactive work first.
    local pair = { pool, other }
    if O.is_background(pool) then pair = { other, pool } end
    for _, name in ipairs(pair) do
      if O.pool_of(name) then
        O.push_new(todo, name)
      elseif name == pool then
        O.push_new(O.told, name)
      end
    end
  end
  for _, pool in ipairs(todo) do O.push_new(O.told, pool) end
  if not O.shared.ceiling[1][1] and not O.shared.ceiling[2][1] then
    for _, pool in ipairs(todo) do O.serve_pool(pool) end
  else
    -- The global ceiling was full: pools take turns, a slot each.
    for _, pool in ipairs(todo) do
      if O.waits_in(pool) then O.wait_for_ceiling(pool) end
    end
    for _ = 1, O.CEILING_TURNS do
      if O.grants_left == 0 then break end
      local pool = O.next_at_ceiling()
      if not pool then break end
      O.leave_ceiling(pool)
      if O.serve_pool(pool, 1) > 0 and O.waits_in(pool) then O.wait_for_ceiling(pool) end
    end
    if O.next_at_ceiling() then O.more = true end
  end
  for _, pool in ipairs(todo) do O.drop_if_idle(pool) end
end

-- ---- gateways that go

-- Everything `gateway` is recorded as holding becomes `new`, `fields` in
-- order.
function O.replace_holdings(gateway, fields, new)
  local changed, names, by_pool = {}, {}, {}
  for field, n in pairs(O.reclaim(O.HELD .. gateway)) do changed[field] = -n end
  if #fields > 0 then O.prefetch(O.TOTALS, fields) end
  for i = 1, #fields do
    local field = fields[i]
    O.add(O.HELD .. gateway, field, new[i])
    changed[field] = (changed[field] or 0) + new[i]
  end
  local function lists_of(pool)
    if not by_pool[pool] then
      by_pool[pool] = { t = {}, k = {} }
      names[#names + 1] = pool
    end
    return by_pool[pool]
  end
  for field, n in pairs(changed) do
    if n ~= 0 then
      if sub(field, 1, 2) == 'p|' then lists_of(sub(field, 3)) end
      local kind, pool, id = string.match(field, '^([tk])|(.*)|([^|]*)$')
      if kind then
        local list = lists_of(pool)[kind]
        list[#list + 1] = id
      end
    end
  end
  table.sort(names, O.by_bytes)
  for _, pool in ipairs(names) do
    O.recount_in(pool, by_pool[pool].t, by_pool[pool].k)
    O.touch(pool)
  end
end

-- ---- the frame of a call

-- Forget the order: every place, offer and standing, but not who holds what.
-- Slots on offer are freed when their time is up. Done at once, and whole by
-- itself, so what follows starts from what it leaves.
function O.wipe(algorithm)
  local all = call('HGETALL', O.LINES)
  -- The first write is the one that is refused without memory.
  call('HSET', O.LINES, '#', O.pack_shared())
  local keys = { O.ORDER .. 'pools', O.ORDER .. 'tickets' }
  local starving = {}
  for _, pool in ipairs(call('SMEMBERS', O.ORDER .. 'pools')) do
    keys[#keys + 1] = O.ORDER .. 'order:' .. pool
    keys[#keys + 1] = O.ORDER .. 'index:' .. pool
    starving[#starving + 1] = 'wa|' .. pool
  end
  for _, line in ipairs(O.shared.voided) do keys[#keys + 1] = O.waits_of(line[1], line[2]).key end
  for i = 1, #all, 2 do
    if all[i] ~= '#' then
      local gateway, _, line = sub(all[i], 2), unpack_all(all[i + 1])
      keys[#keys + 1] = O.waits_of(gateway, line).key
      keys[#keys + 1] = O.ORDER .. 'offers:' .. gateway
    end
  end
  for i = 1, #keys, 1000 do call('UNLINK', unpack(keys, i, min(i + 999, #keys))) end
  O.in_pieces('HDEL', O.TOTALS, starving)
  local turns, ledger = O.shared.turns, O.shared.ledger
  O.shared = O.unpack_shared(false)
  O.shared.turns, O.shared.ledger, O.shared.algorithm = turns, ledger, algorithm
  O.lines, O.waits, O.offers = {}, {}, {}
  call('DEL', O.LINES)
  call('HSET', O.LINES, '#', O.pack_shared())
end

-- Run a script. What Lua itself trips over is a record that is not there, or
-- is not what it should be. The order would never recover from that, so it is
-- forgotten, from what is stored and not from what this call made of it.
-- Errors of Redis and of the caller's are tables. xpcall, since Redis' own
-- pcall makes text of them.
function O.guarded(script)
  local ok, result = xpcall(script, function(e) return e end)
  if ok then return result end
  if type(result) == 'string' and ARGV[6] ~= '' then
    local read, shared = pcall(O.unpack_shared, call('HGET', O.LINES, '#'))
    O.shared = read and shared or O.unpack_shared(false)
    O.wipe(ARGV[5])
  end
  error(result, 0)
end

O.live, O.ordering = 0, 0
function O.count_live()
  O.live, O.ordering = 0, 0
  for _, gateway in ipairs(call('ZRANGEBYSCORE', O.REPLICAS, now + 1, '+inf')) do
    if O.live_until[gateway] == nil then O.live = O.live + 1 end
  end
  for _, member in ipairs(call('ZRANGEBYSCORE', O.ORDERING, now + 1, '+inf')) do
    if O.live_until[sub(member, 3)] == nil and sub(member, 1, 1) == ARGV[5] then O.ordering = O.ordering + 1 end
  end
  -- What this call has changed.
  for _, at in pairs(O.live_until) do
    if at > now then O.live, O.ordering = O.live + 1, O.ordering + 1 end
  end
end
-- Whether every live gateway orders by the same algorithm. If not, that is
-- noted; if so, what an order of others left behind is wiped.
function O.all_take_part()
  O.count_live()
  if O.live > O.ordering then
    if not O.shared.mixed then
      O.shared.mixed = true
      call('HSET', O.LINES, '#', O.pack_shared())
    end
    return false
  end
  if O.shared.mixed or (O.shared.algorithm and O.shared.algorithm ~= ARGV[5]) then O.wipe(ARGV[5]) end
  O.shared.algorithm = ARGV[5]
  return true
end

O.epoch = tonumber(ARGV[7])
-- Read who calls; why it is refused, if it is.
function O.enter()
  O.caller = ARGV[6]
  local found = call('HMGET', O.LINES, '#', '@' .. O.caller)
  O.shared = O.unpack_shared(found[1])
  local no_lines = O.lines
  if (tonumber(call('ZSCORE', O.REPLICAS, O.caller)) or 0) <= now then return O.NOT_LIVE end
  if not O.all_take_part() then return O.OLD_GATEWAY end
  -- A wipe has taken it along.
  if O.lines == no_lines then O.line_of(O.caller, found[2]) end
end
function O.begin()
  local refused = O.enter()
  if refused then return refused end
  local l = O.line_of(O.caller)
  if not l or l.epoch ~= O.epoch then return O.START_OVER end
  l.seen = now
  O.expire()
end

-- Collect what is on offer to the caller, and serve what has room.
function O.finish()
  O.sweep()
  if O.caller then O.collect() end
  for _ = 1, O.ROUNDS do
    O.touch_those_behind()
    if #O.touched == 0 and #O.shared.due == 0 and not O.next_at_ceiling() then break end
    O.serve_touched()
    if #O.touched == 0 then break end
  end
  for _, pool in ipairs(O.touched) do
    O.push_new(O.told, pool)
    O.leave_for_later(pool)
  end
  O.touched = {}
end

-- ---- prices

O.prices, O.prices_changed = {}, {}
function O.price_of(pool)
  local r = O.prices[pool]
  if not r then
    local s = call('HGET', O.ORDER .. 'prices', pool)
    r = { 0, 0, 0, 0, 0 }
    if s then r = { unpack_all(s) } end
    O.prices[pool] = r
  end
  return r
end

-- ---- writing it all down

O.record_of = {
  g = function(p, r)
    return p.groups[r.name], pack(r.seq, r.w, r.v, r.held, r.clock, r.slot_weight, r.waiting,
      r.running, r.tenants, r.active, r.open, r.held_n, r.weights, r.steps, r.at)
  end,
  t = function(p, r)
    return p.tenants[r.id], pack(r.seq, r.group, r.w, r.cap, r.v, r.held, r.clock, r.waiting,
      r.running, r.keys, r.idle, r.ready, r.at)
  end,
  k = function(p, r)
    return p.keys[r.id], pack(r.seq, r.tenant, r.w, r.cap, r.v, r.held, r.waiting, r.running,
      r.seat, r.at)
  end,
}
function O.flush_pool(p)
  O.scan(p)
  local set, del = {}, {}
  if p.new then call('SADD', O.ORDER .. 'pools', p.name) end
  local own = pack(p.ledger, p.seq, p.arrivals, p.seeded, p.clock_g, p.clock, p.slot_weight,
    p.waiting, p.waiting_keys, p.active, p.open, p.held_n, p.empty, p.tenants_n, p.quiet_n,
    p.weights, p.steps)
  if own ~= p.stored then set = { '#', own } end
  local limits = pack(p.cap, p.model_cap, p.floor, p.global_cap, p.global_share)
  if limits ~= p.limits then
    set[#set + 1] = 'c'
    set[#set + 1] = limits
  end
  for _, r in ipairs(p.saved) do
    local now_there, packed = O.record_of[sub(r.field, 1, 1)](p, r)
    if not now_there then
      if p.raw[r.field] then del[#del + 1] = r.field end
    elseif now_there == r and packed ~= p.raw[r.field] then
      set[#set + 1] = r.field
      set[#set + 1] = packed
    end
  end
  O.in_pieces('HSET', p.key, set)
  O.in_pieces('HDEL', p.key, del)
  local gone, new = {}, {}
  for _, at in pairs(O.indexes[p.index] or {}) do
    for m in pairs(at.del) do gone[#gone + 1] = m end
    for m in pairs(at.add) do
      new[#new + 1] = 0
      new[#new + 1] = m
    end
  end
  O.in_pieces('ZREM', p.index, gone)
  O.in_pieces('ZADD', p.index, new)
end
function O.flush()
  local set, del = { '#', O.pack_shared() }, {}
  for gateway, l in pairs(O.lines) do
    if l then
      set[#set + 1] = '@' .. gateway
      set[#set + 1] = pack(l.epoch, l.line, l.seen, l.strikes, l.struck, l.muted)
    end
  end
  -- First of all, since Redis refuses the first write when it is out of
  -- memory, and none after it.
  O.in_pieces('HSET', O.LINES, set)

  for key, fields in pairs(O.recounted) do
    set, del = {}, {}
    for field in pairs(fields) do
      local n = O.counts[key][field]
      if n == 0 then
        del[#del + 1] = field
      else
        set[#set + 1] = field
        set[#set + 1] = n
      end
    end
    O.in_pieces('HSET', key, set)
    O.in_pieces('HDEL', key, del)
  end
  set, del = {}, {}
  for id in pairs(O.holds_changed) do
    if O.holds[id] then
      set[#set + 1] = O.holds[id]
      set[#set + 1] = id
    else
      del[#del + 1] = id
    end
  end
  O.in_pieces('ZADD', O.HOLDS, set)
  O.in_pieces('ZREM', O.HOLDS, del)
  set, del = {}, {}
  for id in pairs(O.tickets_changed) do
    if O.tickets[id] then
      set[#set + 1] = id
      set[#set + 1] = O.tickets[id]
    else
      del[#del + 1] = id
    end
  end
  O.in_pieces('HSET', O.ORDER .. 'tickets', set)
  O.in_pieces('HDEL', O.ORDER .. 'tickets', del)
  for _, of in pairs(O.waits) do
    O.in_pieces('ZREM', of.key, of.del)
    set = {}
    for id, w in pairs(of.add) do
      set[#set + 1] = 0
      set[#set + 1] = O.enc(id) .. pack(w.pool, w.key, w.arrival, w.turn, w.cost, w.slots, w.hold)
    end
    O.in_pieces('ZADD', of.key, set)
  end
  for gateway, changed in pairs(O.offers_changed) do
    set, del = {}, {}
    for id in pairs(changed) do
      local g, field = O.offers[gateway][id], string.format('%.0f', id)
      if g then
        local at = g.at
        set[#set + 1] = field
        set[#set + 1] = pack(g.turn, g.pool, g.slots, at.ledger, at.group, at.tenant, at.key,
          at.seq_g, at.seq_t, at.seq_k, at.w_g, at.w_t, at.w_k, at.cost)
      else
        del[#del + 1] = field
      end
    end
    O.in_pieces('HSET', O.ORDER .. 'offers:' .. gateway, set)
    O.in_pieces('HDEL', O.ORDER .. 'offers:' .. gateway, del)
  end
  for pool in pairs(O.prices_changed) do
    call('HSET', O.ORDER .. 'prices', pool, pack(unpack(O.prices[pool])))
  end
  for _, p in pairs(O.pools) do
    if p then O.flush_pool(p) end
  end
  for pool in pairs(O.dropped) do
    call('UNLINK', O.ORDER .. 'order:' .. pool, O.ORDER .. 'index:' .. pool)
    call('SREM', O.ORDER .. 'pools', pool)
  end
  for _, command in ipairs(O.commands) do call(unpack(command)) end
  -- Last, when what they are poked for is there.
  for gateway in pairs(O.pokes) do call('PUBLISH', O.channel_of(gateway), '') end
end

-- How long the gateway is asked to wait. No longer than it ever is, or the
-- clock went back since.
function O.mute_of(line)
  local left = line.muted - now
  return left > 0 and left <= O.MAX_MUTE_MS and left or 0
end

function O.exact(x) return string.format('%.17g', x) end
-- The reply: numbers and text in a row, each list after its length. `seeded`
-- and `took` are a seed's answer.
function O.answer(seeded, took)
  local l = O.caller and O.line_of(O.caller)
  local out = { 1, l and l.line or 0, l and O.mute_of(l) or 0, O.more and 1 or 0, now,
    O.count(O.TOTALS, 'g'), seeded or 0, took and 1 or 0, #O.grants }
  local function tell(...)
    for _, x in ipairs({ ... }) do out[#out + 1] = x end
  end
  for _, g in ipairs(O.grants) do
    local at = g.at
    tell(g.id, g.pool, at.tenant, at.key, g.slots, at.ledger, at.group, at.seq_g, at.seq_t,
      at.seq_k, O.exact(at.w_g), O.exact(at.w_t), O.exact(at.w_k), O.exact(at.cost))
  end
  tell(#O.told)
  for _, pool in ipairs(O.told) do
    local p, r = O.pool_of(pool), O.price_of(pool)
    tell(pool, O.count(O.TOTALS, 'p|' .. pool), p and p.waiting or 0, p and p.waiting_keys or 0,
      O.exact(r[3]), O.exact(r[4]))
  end
  return out
end

function O.read_limits()
  return { cap = O.number(), model_cap = O.number(), floor = O.number(), global_cap = O.number(),
    global_share = O.number() }
end
function O.set_limits(p, limits)
  for name, n in pairs(limits) do p[name] = n end
end
-- The pool's order, made if there is none.
function O.make_pool(name, limits, fields)
  local p = O.pool_of(name, fields)
  if not p then
    -- By the clock, so that not even a server that lost everything names two
    -- ledgers alike.
    O.shared.ledger = max(O.now_us, O.shared.ledger + 1)
    p = {
      name = name, key = O.ORDER .. 'order:' .. name, index = O.ORDER .. 'index:' .. name, raw = {},
      groups = {}, tenants = {}, keys = {}, saved = {}, changed_t = {}, changed_g = {}, new = true,
      ledger = O.shared.ledger, seq = 0, arrivals = 0, seeded = false, clock_g = 0, clock = 0,
      slot_weight = 0, waiting = 0, waiting_keys = 0, active = 0, open = 0, held_n = 0, empty = 0,
      tenants_n = 0, quiet_n = 0, weights = {}, steps = {},
    }
    O.pools[name] = p
  end
  O.set_limits(p, limits)
  return p
end
