-- One order for every gateway: `ClusterOrder` in obleth-fairshare's
-- cluster.rs, step by step, whose text says why.
--
-- Beside the pools (see above), under the order's prefix:
--   lines (KEYS[7])     `@<gateway>` its line, `#` what is one for all, `!` if
--                       there is anything in the next
--   outside             counts of tenants and keys that gateways changed which
--                       claim their slots still, or again (`slot_helpers`)
--   waits:<gw>|<line>   its waiting requests, by its own number for them
--   offers:<gw>         slots it is to collect, by the same number
--   tickets             which waiting request a session's held slot is for
--   pools               the pools that have an order
--   prices              what a pool's requests cost and how long they run
--   poke:<gw>           the channel that says that something is on offer, and
--                       the number of that offer
local OFFER_MS, SEEN_MS, STRIKE_MS, MAX_MUTE_MS = 250, 300, 10000, 4000
local SWEEP, EXPIRED, CEILING_TURNS, ROUNDS, OUTSIDE = 16, 16, 32, 4, 200
local NOT_LIVE, OLD_GATEWAY, START_OVER = -4, -2, -5

function O.unpack_shared(s)
  local x = {}
  if s then
    x.turns, x.ledger, x.mixed, x.algorithm, x.due, x.ceiling, x.behind, x.voided, x.beat_at, x.aside =
      unpack_all(s)
    -- A record of a gateway that knows of none.
    x.aside = x.aside or {}
  else
    x.turns, x.ledger, x.mixed, x.algorithm = 0, 0, false, false
    x.due, x.ceiling, x.behind, x.voided, x.beat_at, x.aside = {}, { {}, {} }, {}, {}, '', {}
  end
  return x
end
function O.pack_shared()
  local x = O.shared
  return pack(x.turns, x.ledger, x.mixed, x.algorithm, x.due, x.ceiling, x.behind, x.voided, x.beat_at, x.aside)
end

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

-- ---- models set aside: pairs of a name, the interactive pool's or `*` for
-- all of them, and until when

function O.is_aside(pool)
  local aside = O.shared.aside
  if not aside[1] then return false end
  local name = O.is_background(pool) and 'm:' .. sub(pool, 3) or pool
  for i = 1, #aside do
    if aside[i][1] == name or aside[i][1] == '*' then return true end
  end
  return false
end
-- Whether a claim for one of them waits below the global ceiling.
function O.claims_wait() return O.shared.aside[1] and O.count(O.TOTALS, 'w') > now or false end
-- How many requests run in all pools before the call, if it may matter.
function O.note_running()
  if O.shared.aside[1] then O.running = O.count(O.TOTALS, 'g') end
end
function O.drop_past_aside()
  local aside = O.shared.aside
  for i = #aside, 1, -1 do
    if aside[i][2] <= now then table.remove(aside, i) end
  end
end

-- ---- who holds how much

-- What a request counts under: one each, but for the second, its slots.
function O.fields_of(pool, id, key)
  local fields = { 'g', 'p|' .. pool, 't|' .. pool .. '|' .. id, 'k|' .. pool .. '|' .. key }
  if O.is_background(pool) then fields[5] = 'n|' .. pool end
  return fields
end
-- ---- the frame of a call

-- How many gateways are live and how many of them take part, and whether the
-- caller is.
function O.count_live()
  local live, ordering, caller_is_live = 0, 0, false
  -- What this call has changed, by gateway: until when they are live.
  local known = O.live_until or {}
  local names = call('ZRANGEBYSCORE', O.REPLICAS, now + 1, '+inf')
  for i = 1, #names do
    if names[i] == O.caller then caller_is_live = true end
    if known[names[i]] == nil then live = live + 1 end
  end
  names = call('ZRANGEBYSCORE', O.ORDERING, now + 1, '+inf')
  for i = 1, #names do
    if sub(names[i], 1, 1) == ARGV[5] and known[sub(names[i], 3)] == nil then ordering = ordering + 1 end
  end
  for _, at in pairs(known) do
    if at > now then live, ordering = live + 1, ordering + 1 end
  end
  O.live, O.ordering = live, ordering
  return caller_is_live
end
-- More has changed than was noted ('2'): no order to go on with.
function O.take_shared(shared, outside)
  O.shared, O.outside = O.unpack_shared(shared), outside
  if outside == '2' then O.shared.mixed = true end
end
-- Read who calls; why it is refused, if it is.
function O.enter()
  O.caller = ARGV[6]
  local found = call('HMGET', O.LINES, '#', '@' .. O.caller, '!')
  O.take_shared(found[1], found[3])
  local no_lines = O.lines
  if not O.count_live() then return NOT_LIVE end
  if (O.live > O.ordering or O.shared.mixed or O.shared.algorithm ~= ARGV[5]) and not O.all_take_part() then
    return OLD_GATEWAY
  end
  -- A wipe has taken it along.
  if O.lines == no_lines then O.line_of(O.caller, found[2]) end
  if O.shared.aside[1] then O.drop_past_aside() end
  O.note_running()
end
-- The same for a call that has to know its line. Then held slots that ran out
-- are freed.
function O.begin()
  local refused = O.enter()
  if refused then return refused end
  local l = O.line_of(O.caller)
  if not l or l.epoch ~= O.epoch then return START_OVER end
  l.seen = now
  O.expire()
end
function O.expire()
  if O.outside then O.count_again() end
  local due = call('ZRANGEBYSCORE', O.HOLDS, '-inf', now, 'LIMIT', 0, EXPIRED + 1)
  if due[1] then O.free_expired(due) end
end
function O.new_pool(name, limits)
  -- By the clock, so that not even a server that lost everything names two
  -- ledgers alike.
  O.shared.ledger = max(O.now_us, O.shared.ledger + 1)
  local p = O.as_pool(name, limits, O.shared.ledger, 0, 0, false, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, {}, {})
  p.new = true
  O.pools[name] = p
  return p
end
-- Whether nobody waits for this pool nor is there anything else to see to, but
-- for what is on offer to the caller. Then an arrival with room and the end of
-- a request take a short way (`calmly`). `p`: the pool's record, false for none.
function O.is_calm(name, p)
  local x = O.shared
  if p and (p.waiting > 0 or p.changed_t or p.changed_g) or sub(name, 1, 2) == 'b:' or x.voided[1] or x.due[1]
    or x.behind[1] or x.ceiling[1][1] or x.ceiling[2][1]
    or x.aside[1] and (O.is_aside(name) or O.claims_wait()) then
    return false
  end
  local other = O.sibling(name)
  if other and O.pools[other] == nil and call('EXISTS', O.ORDER .. 'order:' .. other) == 0 then
    O.pools[other] = false
  end
  if other and O.pools[other] ~= false then return false end
  O.define('calmly')
  return true
end
function O.has_offers() return call('EXISTS', O.ORDER .. 'offers:' .. O.caller) == 1 end

-- ---- prices

function O.price_of(pool)
  local r = O.prices[pool]
  if not r then
    local s = call('HGET', O.ORDER .. 'prices', pool)
    r = s and { unpack_all(s) } or { 0, 0, 0, 0, 0 }
    O.prices[pool] = r
  end
  return r
end

-- ---- writing it all down

function O.record_of(r)
  local kind = r.kind_of
  if kind == 'g' then
    return pack(r.seq, r.w, r.v, r.held, r.clock, r.slot_weight, r.waiting, r.running, r.tenants,
      r.active, r.open, r.held_n, r.weights, r.steps, r.at)
  elseif kind == 't' then
    return pack(r.seq, r.group, r.w, r.cap, r.v, r.held, r.clock, r.waiting, r.running, r.keys,
      r.idle, r.ready, r.at)
  end
  return pack(r.seq, r.tenant, r.w, r.cap, r.v, r.held, r.waiting, r.running, r.seat, r.at)
end
function O.flush_pool(p)
  if p.changed_t or p.changed_g then O.scan(p) end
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
  for i = 1, #p.saved do
    local r = p.saved[i]
    local field = r.field
    if not r.gone then
      local packed = O.record_of(r)
      if packed ~= p.raw[field] then
        set[#set + 1] = field
        set[#set + 1] = packed
      end
    elseif p.raw[field] then
      -- Unless there is a new one under this name.
      local of = r.kind_of == 'g' and p.groups or r.kind_of == 't' and p.tenants or p.keys
      if not of[r.name or r.id] then del[#del + 1] = field end
    end
  end
  if set[1] then O.in_pieces('HSET', p.key, set) end
  if del[1] then O.in_pieces('HDEL', p.key, del) end
  local parts = O.indexes and O.indexes[p.index]
  if parts then
    local gone, new = {}, {}
    for _, part in pairs(parts) do
      for m in pairs(part.del) do gone[#gone + 1] = m end
      for m in pairs(part.add) do
        new[#new + 1] = 0
        new[#new + 1] = m
      end
    end
    if gone[1] then O.in_pieces('ZREM', p.index, gone) end
    if new[1] then O.in_pieces('ZADD', p.index, new) end
  end
end
function O.flush()
  local set, del = { '#', O.pack_shared() }, nil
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
    local counts = O.counts[key]
    for field in pairs(fields) do
      local n = counts[field]
      if n == 0 then
        del[#del + 1] = field
      else
        set[#set + 1] = field
        set[#set + 1] = n
      end
    end
    if set[1] then O.in_pieces('HSET', key, set) end
    if del[1] then O.in_pieces('HDEL', key, del) end
  end
  if O.holds then O.flush_holds() end
  if O.waits then O.flush_waits() end
  if O.offers_changed then O.flush_offers() end
  for pool in pairs(O.priced or {}) do call('HSET', O.ORDER .. 'prices', pool, pack(unpack(O.prices[pool]))) end
  for _, p in pairs(O.pools) do
    if p then O.flush_pool(p) end
  end
  -- A slot below the global ceiling may be for a claim.
  local freed = O.claims_wait() and (O.held_back or O.count(O.TOTALS, 'g') < O.running)
  for pool in pairs(O.dropped or {}) do
    call('UNLINK', O.ORDER .. 'order:' .. pool, O.ORDER .. 'index:' .. pool)
    call('SREM', O.ORDER .. 'pools', pool)
  end
  for _, command in ipairs(O.commands or {}) do call(unpack(command)) end
  -- Last, when what they are poked for is there.
  for gateway, turn in pairs(O.pokes or {}) do
    call('PUBLISH', O.channel_of(gateway), string.format('%.0f', turn))
  end
  if freed then call('PUBLISH', ARGV[8], O.shared.aside[1][1]) end
end

function O.exact(x) return string.format('%.17g', x) end
-- The reply: numbers and text in a row, each list after its length. `seeded`
-- and `took` are a seed's answer.
function O.answer(seeded, took)
  local l = O.caller and O.line_of(O.caller)
  -- How long it is asked to wait. No longer than anyone ever is, or the clock
  -- went back since.
  local mute = l and l.muted - now or 0
  if mute < 0 or mute > MAX_MUTE_MS then mute = 0 end
  local out = { 1, l and l.line or 0, mute, O.more and 1 or 0, now, O.shared.turns,
    O.count(O.TOTALS, 'g'), seeded or 0, took and 1 or 0, #O.grants }
  local n = 10
  for _, g in ipairs(O.grants) do
    local at = g.at
    out[n + 1], out[n + 2], out[n + 3], out[n + 4], out[n + 5] = g.id, g.pool, at.tenant, at.key, g.slots
    out[n + 6], out[n + 7], out[n + 8], out[n + 9], out[n + 10] = at.ledger, at.group, at.seq_g, at.seq_t,
      at.seq_k
    out[n + 11], out[n + 12] = O.exact(at.w_g), O.exact(at.w_t)
    out[n + 13], out[n + 14] = O.exact(at.w_k), O.exact(at.cost)
    n = n + 14
  end
  out[n + 1] = #O.told
  n = n + 1
  for _, pool in ipairs(O.told) do
    local p, r = O.pool_of(pool), O.price_of(pool)
    out[n + 1], out[n + 2] = pool, O.count(O.TOTALS, 'p|' .. pool)
    out[n + 3], out[n + 4] = p and p.waiting or 0, p and p.waiting_keys or 0
    out[n + 5], out[n + 6] = O.exact(r[3]), O.exact(r[4])
    n = n + 6
  end
  -- What a wipe that follows takes along is none.
  local aside = O.caller and O.shared.aside or {}
  out[n + 1] = #aside
  n = n + 1
  for i = 1, #aside do
    out[n + 1], out[n + 2] = aside[i][1], aside[i][2] - now
    n = n + 2
  end
  out[n + 1], out[n + 2], out[n + 3], out[n + 4] = O.taken, O.lapsed, O.refunded, O.voided
  return out
end

-- ---- serving what was freed

O.section('rules', function()
  function O.add(owner, field, n)
    O.change(owner, field, n)
    O.change(O.TOTALS, field, n)
  end
  function O.free(owner, field, n)
    n = min(n, O.count(owner, field))
    if n > 0 then O.add(owner, field, -n) end
  end
  -- A request that `from` held, if anyone, is held by `to`, if by anyone.
  function O.pass(from, to, fields, slots)
    for i = 1, #fields do
      local n = i == 2 and slots or 1
      if from then O.free(from, fields[i], n) end
      if to then O.add(to, fields[i], n) end
    end
  end

  function O.offers_of(gateway)
    O.offers = O.offers or {}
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
  function O.waits_in(pool)
    local p = O.pool_of(pool)
    return p and p.waiting > 0
  end
  -- With nothing waiting or running nobody is ahead of anyone. The order of a
  -- model set aside goes when nobody waits.
  function O.drop_if_idle(pool)
    local p = O.pool_of(pool)
    if p and p.waiting == 0 and (O.count(O.TOTALS, 'p|' .. pool) == 0 or O.is_aside(pool)) then
      O.pools[pool] = false
      O.dropped = O.dropped or {}
      O.dropped[pool] = true
      O.set_count(O.TOTALS, 'wa|' .. pool, 0)
      if O.shared.behind[1] then O.no_longer_behind(pool) end
    end
  end
  -- Serve the pools something was freed in, and those left over.
  function O.serve_touched()
    local todo, names = {}, O.touched
    O.touched = {}
    if O.shared.due[1] then
      for _, pool in ipairs(O.shared.due) do O.push_new(names, pool) end
      O.shared.due = {}
    end
    for i = 1, #names do
      -- Interactive work first.
      local pool = names[i]
      local first, second = pool, O.sibling(pool)
      if O.is_background(pool) then first, second = second, pool end
      if O.pool_of(first) then O.push_new(todo, first) end
      if second and O.pool_of(second) then O.push_new(todo, second) end
      if not O.pool_of(pool) then O.push_new(O.told, pool) end
    end
    for i = 1, #todo do O.push_new(O.told, todo[i]) end
    if O.shared.ceiling[1][1] or O.shared.ceiling[2][1] then
      O.take_turns(todo)
    else
      for i = 1, #todo do
        if O.pools[todo[i]].waiting > 0 then
          O.serve_pool(todo[i])
        elseif O.shared.behind[1] then
          O.no_longer_behind(todo[i])
        end
      end
    end
    for i = 1, #todo do O.drop_if_idle(todo[i]) end
  end

  -- Collect what is on offer to the caller, and serve what has room.
  function O.finish()
    local shared = O.shared
    if shared.voided[1] then O.sweep() end
    if O.caller and next(O.offers_of(O.caller)) then O.collect() end
    for _ = 1, ROUNDS do
      if shared.behind[1] then O.touch_those_behind() end
      if not O.touched[1] and not shared.due[1]
        and not ((shared.ceiling[1][1] or shared.ceiling[2][1]) and O.next_at_ceiling()) then
        break
      end
      O.serve_touched()
      if not O.touched[1] then break end
    end
    for _, pool in ipairs(O.touched) do
      O.push_new(O.told, pool)
      O.leave_for_later(pool)
    end
    O.touched = {}
  end
end)

-- ---- a slot, or a place in line

O.section('placing', function()
  -- Who waits, by line.
  O.waits = {}
  -- Which waiting request a held slot is for: `<line>|<id>|<gateway>`.
  function O.ticket_text(gateway, line, id) return string.format('%.0f|%.0f|', line, id) .. gateway end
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
    if O.waits_in(other) or O.shared.ceiling[1][1] or O.claims_wait() then
      return max(used, least), false, used
    end
    local global = max(p.global_share - O.count(O.TOTALS, 'g'), 0)
    return max(min(max(p.cap - interactive, 0), used + global), least), true, used
  end
  -- The global ceiling as it is for the pool now. The next slot below it is for
  -- a claim, if one waits, when every pool that waits there has had one since.
  function O.ceiling_of(p)
    if not O.claims_wait() then return p.global_cap end
    local passed, others, list = O.count(O.TOTALS, 'wc'), 0, O.shared.ceiling[1]
    for i = 1, #list do
      if list[i] ~= p.name then others = others + 1 end
    end
    return passed > others and max(p.global_cap - 1, 0) or p.global_cap
  end
  -- An interactive request in line gets a slot that a claim could have had.
  function O.pass_claims(p)
    if not O.is_background(p.name) and O.claims_wait() then O.change(O.TOTALS, 'wc', 1) end
  end
  function O.fits(slots, room, alone, used)
    return used + slots <= room or (alone and used == 0 and room > 0)
  end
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
      local fields = O.fields_of(pool, at.tenant, at.key)
      O.prefetch(O.TOTALS, fields)
      if direct then O.prefetch(owner, fields) end
      O.pass(counted, owner, fields, slots)
      -- The count of held slots, where it was one.
      if counted then O.free(counted, 'h|' .. pool, 1) end
    end
    local grant = { id = id, pool = pool, slots = slots, at = at }
    if direct then
      O.grants[#O.grants + 1] = grant
      return
    end
    grant.turn = O.next_number()
    O.hold_until(offer, now + OFFER_MS)
    O.pokes = O.pokes or {}
    O.pokes[to] = grant.turn
    O.set_offer(to, id, grant)
  end
  function O.flush_waits()
    for _, of in pairs(O.waits) do
      if of.del[1] then O.in_pieces('ZREM', of.key, of.del) end
      local set = {}
      for id, w in pairs(of.add) do
        set[#set + 1] = 0
        set[#set + 1] = O.enc(id) .. pack(w.pool, w.key, w.arrival, w.turn, w.cost, w.slots, w.hold)
      end
      if set[1] then O.in_pieces('ZADD', of.key, set) end
    end
  end
end)

-- ---- those who wait

O.section('serving', function()
  function O.ticket_parts(ticket)
    local line, id, gateway = string.match(ticket, '^(%d+)|(%d+)|(.*)$')
    return gateway, tonumber(line), tonumber(id)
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
  function O.forget_ticket(hold, ticket)
    if hold ~= '' and O.ticket_of(hold) == ticket then O.set_ticket(hold, false) end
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
  -- Whether other models' work is what keeps the background pool from its next
  -- slot. Nothing that ends there touches the pool, so it is noted when to look
  -- again: with fewer than so many requests running, and no interactive pool at
  -- the ceiling.
  function O.note_if_behind(p)
    local pool = p.name
    if not O.is_background(pool) then return end
    local other, running, below = O.sibling(pool), O.count(O.TOTALS, 'g'), p.global_share
    if O.waits_in(other) then return end
    if not O.shared.ceiling[1][1] and not O.claims_wait() then
      local room = max(p.cap - O.count(O.TOTALS, 'p|' .. other), 0)
      if O.count(O.TOTALS, 'p|' .. pool) + max(below - running, 0) >= room then return end
      below = min(below, running)
    end
    O.shared.behind[#O.shared.behind + 1] = { pool, below }
  end
  -- Serve who is next while there is room, at most `most` of them (nil: no
  -- end). How many got a slot.
  function O.serve_pool(pool, most)
    local served, p = 0, O.pool_of(pool)
    if O.shared.behind[1] then O.no_longer_behind(pool) end
    while p and p.waiting > 0 do
      if served == most then return served end
      if O.grants_left == 0 then
        O.leave_for_later(pool)
        return served
      end
      local running, ceiling = O.count(O.TOTALS, 'g'), O.ceiling_of(p)
      if running >= ceiling then
        if running < p.global_cap then O.held_back = true end
        O.wait_for_ceiling(pool)
        return served
      end
      local room, alone, used = O.room_of(p)
      if not O.fits(1, room, alone, used) then
        O.note_if_behind(p)
        return served
      end
      local k = O.pick(p, min(room, used + ceiling - running))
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
        O.pass_claims(p)
        local w = O.take_waiting(of, id)
        O.forget_ticket(w.hold, ticket)
        O.hand_out(gateway, id, pool, w.slots, O.serve(p, k, place, ticket, w.cost))
        O.grants_left = O.grants_left - 1
        served = served + 1
      end
    end
    if O.shared.ceiling[1][1] or O.shared.ceiling[2][1] then O.leave_ceiling(pool) end
    return served
  end
end)

-- ---- slots held for sessions

O.section('holding', function()
  -- Until when slots are held, by hold id (false for not at all), and which
  -- waiting request such a slot is for; what changed of both; and commands
  -- for flush(), for what is not read again.
  O.holds, O.holds_changed, O.tickets, O.tickets_changed, O.commands = {}, {}, {}, {}, {}
  function O.later(...)
    O.commands[#O.commands + 1] = { ... }
  end
  function O.held_until(id)
    if O.holds[id] == nil then O.holds[id] = tonumber(call('ZSCORE', O.HOLDS, id)) or false end
    return O.holds[id]
  end
  function O.hold_until(id, at)
    O.holds[id] = at
    O.holds_changed[id] = true
  end
  function O.unlist_hold(pool, id) O.later('ZREM', O.HOLDS .. ':' .. pool, id) end
  function O.set_ticket(hold, ticket)
    O.tickets[hold] = ticket
    O.tickets_changed[hold] = true
  end
  function O.ticket_of(hold)
    if O.tickets[hold] == nil then O.tickets[hold] = call('HGET', O.ORDER .. 'tickets', hold) end
    return O.tickets[hold]
  end
  function O.flush_holds()
    local set, del = {}, {}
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
  end
end)

-- ---- arrivals

O.section('arriving', function()
  function O.place_of(w) return O.enc(w.arrival) .. O.enc(w.turn) end
  function O.put_waiting(of, id, w)
    of.known[id] = w
    of.add[id] = w
  end
  -- `limits`: cap, model cap, floor, global cap and global share.
  function O.set_limits(p, limits)
    p.cap, p.model_cap, p.floor, p.global_cap, p.global_share = unpack(limits)
  end
  -- The pool's order, made if there is none.
  function O.make_pool(name, limits, fields)
    local p = O.pool_of(name, fields)
    if p then
      O.set_limits(p, limits)
      return p
    end
    return O.new_pool(name, limits)
  end
end)

-- ---- the short ways, where nobody waits

O.section('calmly', function()
  local function save(p, r)
    if not r.saved then
      r.saved = true
      p.saved[#p.saved + 1] = r
    end
  end
  -- The short way of one request that finds nobody waiting and room: `meta` and
  -- `serve_now`, where every level is the clock, nobody is held and no key is in
  -- line. False, with nothing changed, if there is more to it than that.
  function O.serve_at_once(a, p, w)
    local pool, limits = a.pool, a.limits
    local totals, other = O.TOTALS, O.sibling(pool)
    local used, room = O.count(totals, 'p|' .. pool), limits[1]
    if other then room = max(limits[1] - O.count(totals, 'n|' .. other), 0) end
    local tenant_runs, key_runs = O.count(totals, w.of_tenant), O.count(totals, w.of_key)
    if O.count(totals, 'g') >= limits[4] or (used + w.slots > room and (used > 0 or room == 0))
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
    local held = w.hold ~= '' and (O.holds and O.held_until(w.hold) or not O.holds and call('ZSCORE', O.HOLDS, w.hold))
    if w.line ~= 0 or held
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
    save(p, g)
    save(p, t)
    save(p, k)

    local mine, own = O.HELD .. O.caller, O.fields_of(pool, w.tenant, w.key)
    O.prefetch(mine, own)
    for i = 1, #own do
      local slots = i == 2 and w.slots or 1
      O.change(mine, own[i], slots)
      O.change(totals, own[i], slots)
    end
    O.grants[#O.grants + 1] = { id = w.id, pool = pool, slots = w.slots, at = {
      ledger = p.ledger, group = w.group, tenant = w.tenant, key = w.key,
      seq_g = g.seq, seq_t = t.seq, seq_k = k.seq, w_g = w_g, w_t = w_t, w_k = w_k, cost = w.cost,
    } }
    return true
  end
  -- The short way of a request that ends where nobody waits: `settle_bill` and
  -- `recount_one`, where every level is the clock, nobody is held and no key is
  -- in line. False, with nothing changed, if there is more to it than that,
  -- or it is the last one there and `may_drop` is false: others may come yet.
  function O.end_at_once(r, p, bill, may_drop)
    local pool, id, key, slots, own, at = r.pool, r.id, r.key, r.slots, r.own, r.at
    local mine = O.HELD .. O.caller
    local totals, g, t, k = O.TOTALS, O.group(p, at.group), O.tenant(p, id), O.key_of(p, key)
    if r.hold ~= '' or r.how == 'u' or at.ledger ~= p.ledger or at.tenant ~= id or at.key ~= key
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
    if is_last and not may_drop then return false end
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
    if is_last then
      O.pools[pool], O.dropped = false, { [pool] = true }
      O.change(totals, 'wa|' .. pool, -O.count(totals, 'wa|' .. pool))
      return true
    end
    g.running = g.running + t_runs - t.running
    g.v, t.v, k.v, t.running, k.running = v_g, v_t, v_k, t_runs, k_runs
    save(p, g)
    save(p, t)
    save(p, k)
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
end)

-- ---- what a gateway says: this one ended, that one came

O.section('reading', function()
  -- A request that ended, from the next arguments. `how`: 's' settle, 'p'
  -- pardon, 'u' undo. `at`: what it was charged.
  function O.read_ended()
    local r, at = {}, {}
    r.pool, r.id, r.key, r.slots = O.args('tttn')
    at.ledger, at.group, at.seq_g, at.tenant, at.seq_t, at.key, at.seq_k, at.w_g, at.w_t, at.w_k,
      at.cost = O.args('ntntntnnnnn')
    r.how, r.held_ms, r.cost, r.hold, r.ttl, r.remember, r.arrived_ago, r.max_held, r.max_run =
      O.args('tnntnnnnn')
    r.at, r.own = at, O.fields_of(r.pool, r.id, r.key)
    return r
  end
  -- Requests of one pool that came. `records` and `running`: what of the
  -- pool's and of the counts is needed for them.
  function O.read_arrived()
    local a, limits, waiters, n = {}, {}, {}, 0
    a.pool, limits[1], limits[2], limits[3], limits[4], limits[5], n = O.args('tnnnnnn')
    local fields, running = {}, { 'g', 'p|' .. a.pool }
    for i = 1, n do
      local w = {}
      w.id, w.line, w.age, w.cost, w.slots, w.group, w.group_weight, w.tenant, w.tenant_weight, w.tenant_cap,
        w.key, w.key_weight, w.key_cap, w.hold = O.args('nnnnntntnntnnt')
      w.of_tenant, w.of_key = 't|' .. a.pool .. '|' .. w.tenant, 'k|' .. a.pool .. '|' .. w.key
      waiters[i] = w
      O.push_new(fields, 'g' .. w.group)
      O.push_new(fields, 't' .. w.tenant)
      O.push_new(fields, 'k' .. w.key)
      O.push_new(running, w.of_tenant)
      O.push_new(running, w.of_key)
    end
    a.limits, a.waiters, a.records, a.running = limits, waiters, fields, running
    return a
  end
end)

O.section('ending', function()
  local RATE_DECAY = 0.995
  -- What it is billed; nil for what it was charged, or nothing.
  function O.price(r)
    if r.how == 'u' then return end
    local rate = O.price_of(r.pool)
    O.priced = O.priced or {}
    O.priced[r.pool] = true
    rate[5] = now
    rate[3] = rate[3] * RATE_DECAY + r.held_ms
    rate[4] = rate[4] * RATE_DECAY + 1
    local ms = r.held_ms * r.slots
    if r.how ~= 's' or not (r.cost > 0 and ms > 0) then return end
    rate[1] = rate[1] * RATE_DECAY + r.cost
    rate[2] = rate[2] * RATE_DECAY + ms
    return ms * rate[1] / rate[2]
  end
  -- A request ended: settle its bill and free its slot, or pass it on.
  function O.end_one(r, bill)
    local p, at = O.pool_of(r.pool), r.at
    if r.how == 'u' then
      if p then O.settle_bill(p, at, -at.cost) end
    elseif bill and p and not O.settle_bill(p, at, bill - at.cost) then
      O.bill_now(p, r.id, r.key, bill)
    end
    if r.hold ~= '' and r.slots == 1 then
      O.define('holding')
      if O.pass_on(p, r) then return end
    end
    O.pass(O.HELD .. O.caller, false, r.own, r.slots)
    if p then O.recount_one(p, r.id, r.key) end
  end
end)

O.section('arriving', function()
  -- It waits in an old line still, and keeps its place under the new one.
  function O.join_again(here, w, ticket)
    local waiting = O.take_waiting(O.waits_of(O.caller, w.line), w.id)
    local at = O.pool_of(waiting.pool)
    local first_part = 'l' .. waiting.key .. O.place_of(waiting)
    local queue = O.part(at.index, 'l' .. waiting.key)
    O.take_out(queue, first_part .. O.ticket_text(O.caller, w.line, w.id))
    O.put_in(queue, first_part .. ticket)
    if waiting.hold ~= '' then O.set_ticket(waiting.hold, ticket) end
    O.put_waiting(here, w.id, waiting)
  end
  function O.join(p, here, line, w)
    local pool = p.name
    if O.offers_of(O.caller)[w.id] or O.waiting_at(here, w.id) then return end
    if w.line ~= 0 and O.waiting_at(O.waits_of(O.caller, w.line), w.id) then
      return O.join_again(here, w, O.ticket_text(O.caller, line, w.id))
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
    if p.waiting == 0 and O.count(O.TOTALS, 'g') < O.ceiling_of(p)
      and (w.tenant_cap == 0 or tenant_runs < w.tenant_cap)
      and (w.key_cap == 0 or key_runs < w.key_cap) and O.fits(w.slots, O.room_of(p)) then
      O.pass_claims(p)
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
  -- From the one at `first` on, if not all.
  function O.take_in(a, first)
    if O.is_aside(a.pool) then return end
    local p, line = O.make_pool(a.pool, a.limits), O.line_of(O.caller).line
    local here = O.waits_of(O.caller, line)
    for i = first or 1, #a.waiters do O.join(p, here, line, a.waiters[i]) end
  end
end)

O.section('holding', function()
  local FORGET_FINISHED = 64
  -- When sessions' last steps finished, where this call has changed that:
  -- false for forgotten.
  O.finished, O.finished_n = {}, 0
  -- The session's next step waits already: it goes on in this slot.
  function O.pass_to_next(p, r)
    local ticket = O.ticket_of(r.hold)
    if not ticket then return false end
    local gateway, line, n = O.ticket_parts(ticket)
    local l = O.line_of(gateway)
    if not l or l.line ~= line then return false end
    local of = O.waits_of(gateway, line)
    local w = O.waiting_at(of, n)
    if not w or w.pool ~= r.pool or w.key ~= r.key or w.slots ~= 1 then return false end
    if gateway ~= O.caller and not O.reachable(gateway) then return false end
    local k = O.key_of(p, r.key)
    if k.tenant ~= r.id then return false end
    O.take_waiting(of, n)
    O.forget_ticket(w.hold, ticket)
    O.hand_out(gateway, n, r.pool, 1, O.serve(p, k, O.place_of(w), ticket, w.cost, true), O.HELD .. O.caller)
    return true
  end
  -- Keep the slot of a session's finished step for the next one: give it to
  -- that one if it waits already, else hold it.
  function O.pass_on(p, r)
    local pool, own, hold_id, mine = r.pool, r.own, r.hold, O.HELD .. O.caller
    local since = max(now - r.remember, 0)
    local old, finished = {}, O.finished[hold_id]
    for _, id in ipairs(call('ZRANGEBYSCORE', O.RECENT, '-inf', since, 'LIMIT', 0,
      FORGET_FINISHED + O.finished_n)) do
      if O.finished[id] == nil and #old < FORGET_FINISHED then old[#old + 1] = id end
    end
    if finished == nil then finished = tonumber(call('ZSCORE', O.RECENT, hold_id)) end
    if #old > 0 then
      O.later('ZREM', O.RECENT, unpack(old))
      O.prefetch(O.CHAIN, old)
      for i = 1, #old do
        O.set_count(O.CHAIN, old[i], 0)
        O.finished[old[i]] = false
        if old[i] == hold_id then finished = nil end
      end
    end
    O.later('ZADD', O.RECENT, now, hold_id)
    O.finished[hold_id] = now
    O.finished_n = O.finished_n + #old + 1
    if finished and finished <= since then finished = nil end
    local chained = finished and max(now - r.arrived_ago, 0) <= finished + r.ttl
    local run = finished and O.count(O.CHAIN, hold_id) or 0
    local waited = (p and p.waiting > 0) or O.shared.ceiling[1][1] or O.shared.ceiling[2][1]
      or O.claims_wait()
    local starving = O.count(O.TOTALS, 'wa|' .. pool)
    if starving <= now then O.set_count(O.TOTALS, 'wa|' .. pool, 0) end
    local held = 'h|' .. pool
    local can = chained and starving <= now and (not waited or run < max(r.max_run, 1))
      and O.count(O.TOTALS, held) < r.max_held and not O.held_until(hold_id)
    for i = 1, #own do can = can and O.count(mine, own[i]) > 0 end
    if not can then
      O.set_count(O.CHAIN, hold_id, 0)
      return false
    end
    O.set_count(O.CHAIN, hold_id, waited and run + 1 or 0)
    if O.pass_to_next(p, r) then return true end
    O.pass(mine, O.HOLD .. hold_id, own, 1)
    O.add(O.HOLD .. hold_id, held, 1)
    O.hold_until(hold_id, now + r.ttl)
    O.later('ZADD', O.HOLDS .. ':' .. pool, now + r.ttl, hold_id)
    return true
  end
end)

O.section('seldom', function()
  function O.set_aside(name, till)
    local aside, known = O.shared.aside, false
    for i = 1, #aside do
      if aside[i][1] == name then
        aside[i][2], known = max(aside[i][2], till), true
      end
    end
    if not known then aside[#aside + 1] = { name, till } end
    -- What is left of its order goes as soon as nobody waits there. Those of
    -- all models are looked at some at a time, by the heartbeats.
    for _, pool in ipairs({ name, O.sibling(name) }) do
      if O.pool_of(pool) then O.touch(pool) end
    end
  end
  -- The callers of these waiting requests have gone.
  function O.let_go(ids)
    local line = O.line_of(O.caller).line
    for i = 1, #ids do
      if O.offers_of(O.caller)[ids[i]] then
        O.refunded = O.refunded + 1
        O.take_back(O.caller, ids[i])
      else
        local pool = O.drop_place(O.caller, line, ids[i])
        if pool then O.touch(pool) end
      end
    end
  end
end)

-- ---- offers, lines that end, the global ceiling, and gateways that go

O.section('seldom', function()
  -- Free everything `owner` holds; what it was.
  function O.reclaim(owner)
    local held = O.counts_of(owner)
    for field, n in pairs(held) do O.add(owner, field, -n) end
    return held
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
  function O.set_offer(gateway, id, grant)
    O.offers_of(gateway)[id] = grant
    O.offers_changed = O.offers_changed or {}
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
    if p then
      O.settle_bill(p, grant.at, -grant.at.cost)
      O.recount_one(p, grant.at.tenant, grant.at.key)
    end
    O.touch(grant.pool)
  end
  -- Nothing `gateway` has in line or on offer counts any more. `lapsed`: it
  -- left an offer lying.
  function O.void(gateway, lapsed)
    local l, line = O.line_of(gateway), O.next_number()
    if l then
      if lapsed or gateway ~= O.caller then O.voided = O.voided + 1 end
      O.shared.voided[#O.shared.voided + 1] = { gateway, l.line }
      l.line = line
      if lapsed then
        l.strikes = (l.strikes > 0 and now <= l.struck + STRIKE_MS) and l.strikes + 1 or 1
        l.struck = now
        l.muted = now + (l.strikes == 1 and 0 or min(125 * 2 ^ min(l.strikes, 6), MAX_MUTE_MS))
      end
    else
      O.lines[gateway] = { epoch = 0, line = line, seen = 0, strikes = 0, struck = 0, muted = 0 }
    end
    local offers = O.offers_in_turn(gateway)
    if lapsed then O.lapsed = O.lapsed + #offers else O.refunded = O.refunded + #offers end
    for i = 1, #offers do O.take_back(gateway, offers[i].id) end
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
  function O.free_expired(due)
    if #due > EXPIRED then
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
    local left = SWEEP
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
    O.taken = O.taken + #list
    for _, g in ipairs(list) do
      local id = O.offer_id(O.caller, g.id)
      O.set_offer(O.caller, g.id, nil)
      O.hold_until(id, false)
      for field, n in pairs(O.reclaim(O.HOLD .. id)) do O.add(O.HELD .. O.caller, field, n) end
      O.grants[#O.grants + 1] = g
    end
    O.line_of(O.caller).strikes = 0
  end
  function O.is_live(gateway)
    O.live_until = O.live_until or {}
    if O.live_until[gateway] == nil then
      O.live_until[gateway] = tonumber(call('ZSCORE', O.REPLICAS, gateway)) or 0
    end
    return O.live_until[gateway] > now
  end
  function O.channel_of(gateway) return O.ORDER .. 'poke:' .. gateway end
  -- Whether an offer to `gateway` has a chance to be collected.
  function O.reachable(gateway)
    return O.is_live(gateway)
      and (O.line_of(gateway).seen + SEEN_MS >= now
        or call('PUBSUB', 'NUMSUB', O.channel_of(gateway))[2] > 0)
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
        if not p or running < O.ceiling_of(p) then return pool end
      end
    end
  end
  -- The global ceiling was full: pools take turns, a slot each.
  function O.take_turns(todo)
    for _, pool in ipairs(todo) do
      if O.waits_in(pool) then O.wait_for_ceiling(pool) end
    end
    for _ = 1, CEILING_TURNS do
      if O.grants_left == 0 then break end
      local pool = O.next_at_ceiling()
      if not pool then break end
      O.leave_ceiling(pool)
      if O.serve_pool(pool, 1) > 0 and O.waits_in(pool) then O.wait_for_ceiling(pool) end
    end
    if O.next_at_ceiling() then O.more = true end
  end
  function O.leave_for_later(pool)
    O.push_new(O.shared.due, pool)
    O.more = true
  end
  function O.no_longer_behind(pool)
    for i = #O.shared.behind, 1, -1 do
      if O.shared.behind[i][1] == pool then table.remove(O.shared.behind, i) end
    end
  end
  function O.touch_those_behind()
    if not O.shared.behind[1] or O.shared.ceiling[1][1] or O.claims_wait() then return end
    local running = O.count(O.TOTALS, 'g')
    for _, b in ipairs(O.shared.behind) do
      if running < b[2] then O.touch(b[1]) end
    end
  end
  -- Everything `gateway` is recorded as holding becomes `new`, `fields` in
  -- order.
  function O.replace_holdings(gateway, fields, new)
    local changed = {}
    for field, n in pairs(O.reclaim(O.HELD .. gateway)) do changed[field] = -n end
    if #fields > 0 then O.prefetch(O.TOTALS, fields) end
    for i = 1, #fields do
      local field = fields[i]
      O.add(O.HELD .. gateway, field, new[i])
      changed[field] = (changed[field] or 0) + new[i]
    end
    O.recount_changed(changed)
  end
  -- Take in what gateways that claim have changed.
  function O.count_again()
    local found, changed = call('ZRANGE', O.ORDER .. 'outside', 0, OUTSIDE - 1), {}
    for i = 1, #found do changed[found[i]] = 1 end
    if found[1] then O.later('ZREM', O.ORDER .. 'outside', unpack(found)) end
    if #found < OUTSIDE or call('ZCARD', O.ORDER .. 'outside') == OUTSIDE then
      O.later('HDEL', O.LINES, '!')
    else
      O.more = true
    end
    O.prefetch(O.TOTALS, found)
    O.recount_changed(changed)
  end
  -- These counts changed by so much, other than by a request that ended.
  function O.recount_changed(changed)
    local names, by_pool = {}, {}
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
  -- Whether every live gateway orders by the same algorithm. If not, that is
  -- noted; if so, what an order of others left behind is wiped.
  function O.all_take_part()
    if O.live > O.ordering then
      if not O.shared.mixed then
        O.shared.mixed = true
        call('HSET', O.LINES, '#', O.pack_shared())
      end
      return false
    end
    -- Without an algorithm there is no order: pools that are there all the
    -- same are of one whose record of the lines was lost.
    if O.shared.mixed or O.shared.algorithm ~= ARGV[5]
      and (O.shared.algorithm or call('EXISTS', O.ORDER .. 'pools') == 1) then
      O.wipe(ARGV[5])
    end
    O.shared.algorithm = ARGV[5]
    return true
  end

  -- The keys of waiting requests and offers whose lines nobody knows any more,
  -- by what else names them.
  function O.unknown_lines(keys, pools)
    local function add(gateway, line)
      if line then keys[#keys + 1] = O.ORDER .. 'waits:' .. gateway .. '|' .. line end
      keys[#keys + 1] = O.ORDER .. 'offers:' .. gateway
    end
    for _, pool in ipairs(pools) do
      for _, m in ipairs(redis.pcall('ZRANGEBYLEX', O.ORDER .. 'index:' .. pool, '[l', '(m')) do
        -- After the key's id and the place.
        local line, gateway = string.match(sub(m, 54), '^(%d+)|%d+|(.*)$')
        if line then add(gateway, line) end
      end
    end
    for _, id in ipairs(call('ZRANGE', O.HOLDS, 0, -1)) do
      local gateway = string.match(id, '^offer:(.*)|%d+$')
      if gateway then add(gateway) end
    end
  end

  -- Forget the order: every place, offer and standing, but not who holds what.
  -- Slots on offer are freed when their time is up. Done at once, and whole by
  -- itself, so what follows starts from what it leaves.
  function O.wipe(algorithm)
    local all, is_known = call('HGETALL', O.LINES), call('HEXISTS', O.LINES, '#') == 1
    -- The first write is the one that is refused without memory.
    call('HSET', O.LINES, '#', O.pack_shared())
    local keys = { O.ORDER .. 'pools', O.ORDER .. 'tickets', O.ORDER .. 'outside' }
    local starving, pools = {}, call('SMEMBERS', O.ORDER .. 'pools')
    if not is_known then O.unknown_lines(keys, pools) end
    for _, pool in ipairs(pools) do
      keys[#keys + 1] = O.ORDER .. 'order:' .. pool
      keys[#keys + 1] = O.ORDER .. 'index:' .. pool
      starving[#starving + 1] = 'wa|' .. pool
    end
    for _, line in ipairs(O.shared.voided) do keys[#keys + 1] = O.waits_of(line[1], line[2]).key end
    for i = 1, #all, 2 do
      if sub(all[i], 1, 1) == '@' then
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
    O.lines = {}
    if O.waits then O.waits = {} end
    if O.offers then O.offers = {} end
    call('DEL', O.LINES)
    call('HSET', O.LINES, '#', O.pack_shared())
  end
  function O.flush_offers()
    for gateway, changed in pairs(O.offers_changed) do
      local set, del = {}, {}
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
  end
end)

-- ---- the script

-- Run a script. What Lua itself trips over is a record that is not there, or
-- is not what it should be. The order would never recover from that, so it is
-- forgotten, from what is stored and not from what this call made of it.
-- Errors of Redis and of the caller's are tables. xpcall, since Redis' own
-- pcall makes text of them. How long it took, in µs, is the last thing in
-- every reply that is a list.
function O.guarded(script)
  local ok, result = xpcall(script, function(e) return e end)
  if ok then
    if type(result) == 'table' then result[#result + 1] = floor((os.clock() - started) * 1000000) end
    return result
  end
  if type(result) == 'string' and ARGV[6] ~= '' then
    local read, shared = pcall(O.unpack_shared, call('HGET', O.LINES, '#'))
    O.shared = read and shared or O.unpack_shared(false)
    O.wipe(ARGV[5])
  end
  error(result, 0)
end
