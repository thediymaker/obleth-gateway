-- The order of one pool, function by function as `PoolOrder` in
-- obleth-fairshare's order.rs, whose text says why. Here every set of
-- waiting, held and quiet records is an index kept by scan(), so that a
-- grant does not read everyone who waits.
--
-- `order:<pool>` is a hash of packed records: `#` the pool, `c` its limits,
-- `g<name>`, `t<id>` and `k<id>` its groups, tenants and keys.
-- `index:<pool>` is a sorted set of all their places, told apart by the
-- first byte (standing and turn as bytes that sort like the numbers):
--   G g e  groups with a tenant that can go, with all held, empty
--   T t q  tenants that can go, that are held, and quiet ones, by scope
--   P p    the ones in G and T again, with weight and running before standing
--   r i    a tenant's keys that wait and can go, and idle ones
--   l      a key's waiting requests, oldest first
-- What has only running requests has no place (kinds `a` and `b`).

local CREDIT, FORGET_PER_GRANT, MAX_IDLE_KEYS, MAX_QUIET, EVICT = 8, 16, 512, 512, 64

-- A pool's record with its limits, a group's, a tenant's and a key's, from
-- what is stored of each: all their fields, since a table that is made with
-- them is faster than one that grows.
function O.as_pool(name, limits, ledger, seq, arrivals, seeded, clock_g, clock, slot_weight, waiting,
    waiting_keys, active, open, held_n, empty, tenants_n, quiet_n, weights, steps)
  return {
    name = name, key = O.ORDER .. 'order:' .. name, index = O.ORDER .. 'index:' .. name, new = false,
    ledger = ledger, seq = seq, arrivals = arrivals, seeded = seeded, clock_g = clock_g, clock = clock,
    slot_weight = slot_weight, waiting = waiting, waiting_keys = waiting_keys, active = active,
    open = open, held_n = held_n, empty = empty, tenants_n = tenants_n, quiet_n = quiet_n,
    weights = weights, steps = steps,
    cap = limits[1], model_cap = limits[2], floor = limits[3], global_cap = limits[4],
    global_share = limits[5],
    raw = {}, groups = {}, tenants = {}, keys = {}, saved = {}, changed_t = false, changed_g = false,
  }
end
function O.as_group(name, seq, w, v, held, clock, slot_weight, waiting, running, tenants, active, open,
    held_n, weights, steps, at)
  return {
    kind_of = 'g', field = 'g' .. name, name = name, seq = seq, w = w, v = v, held = held,
    clock = clock, slot_weight = slot_weight, waiting = waiting, running = running, tenants = tenants,
    active = active, open = open, held_n = held_n, weights = weights, steps = steps, at = at,
    -- What it was put there for.
    kind = at and sub(at, 1, 1) or running > 0 and 'a', at_v = v, at_w = w, at_running = running,
    scope = O.BY_GROUP and O.enc(seq) or 'everyone', saved = false, changed = false, gone = false,
  }
end
function O.as_tenant(id, seq, group, w, cap, v, held, clock, waiting, running, keys, idle, ready, at)
  local kind = at and sub(at, 1, 1) or running > 0 and 'b'
  return {
    kind_of = 't', field = 't' .. id, id = id, seq = seq, group = group, w = w, cap = cap, v = v,
    held = held, clock = clock, waiting = waiting, running = running, keys = keys, idle = idle,
    ready = ready, at = at, kind = kind, at_v = v, at_w = w, at_running = running,
    quiet = kind == 'q', saved = false, changed = false, gone = false,
  }
end
-- seat: 'r' in line, 'h' held, 'i' idle, false for none.
function O.as_key(id, seq, tenant, w, cap, v, held, waiting, running, seat, at)
  return {
    kind_of = 'k', field = 'k' .. id, id = id, seq = seq, tenant = tenant, w = w, cap = cap, v = v,
    held = held, waiting = waiting, running = running, seat = seat, at = at,
    head = seat == 'r' and sub(at, 46, 61), saved = false, gone = false,
  }
end

-- The pool's record, false for none. `fields` are records soon needed.
function O.pool_of(name, fields)
  local p = O.pools[name]
  if p ~= nil then return p end
  fields = fields or {}
  local found = call('HMGET', O.ORDER .. 'order:' .. name, '#', 'c', unpack(fields))
  p = false
  if found[1] then
    p = O.as_pool(name, { unpack_all(found[2]) }, unpack_all(found[1]))
    p.stored, p.limits = found[1], found[2]
    for i = 1, #fields do p.raw[fields[i]] = found[i + 2] end
  end
  O.pools[name] = p
  return p
end
-- A record as stored, false for none.
function O.raw(p, field)
  local s = p.raw[field]
  if s == nil then
    s = call('HGET', p.key, field)
    p.raw[field] = s
  end
  return s
end
function O.group(p, name)
  local g = p.groups[name]
  if g == nil then
    local s = O.raw(p, 'g' .. name)
    g = s and O.as_group(name, unpack_all(s))
    p.groups[name] = g
  end
  return g
end
function O.tenant(p, id)
  local t = p.tenants[id]
  if t == nil then
    local s = O.raw(p, 't' .. id)
    t = s and O.as_tenant(id, unpack_all(s))
    p.tenants[id] = t
  end
  return t
end
function O.key_of(p, id)
  local k = p.keys[id]
  if k == nil then
    local s = O.raw(p, 'k' .. id)
    k = s and O.as_key(id, unpack_all(s))
    p.keys[id] = k
  end
  return k
end

-- ---- the rules: standings, levels, and where everyone is kept

O.section('indexing', function()
  -- `to`: the member `r` is to have in the index, or false. `n`: how long the
  -- prefix of the part is that it is and will be in.
  function O.move(p, r, to, n)
    local at = r.at
    if at == to then return end
    if at then O.take_out(O.part(p.index, sub(at, 1, n)), at) end
    if to then O.put_in(O.part(p.index, sub(to, 1, n)), to) end
    r.at = to
  end

  -- What parts are worked out from, without a look at everyone: `weights` has
  -- how many active ones there are of each weight, `steps` how many can go of
  -- each weight with so many running. Both are lists of these numbers in a row,
  -- in no order; `n` more of that kind, and none left at 0.
  function O.tally(list, n, w, running)
    local size = running and 3 or 2
    for i = 1, #list, size do
      if list[i] == w and (not running or list[i + 1] == running) then
        local at, last = i + size - 1, #list
        list[at] = list[at] + n
        if list[at] == 0 then
          for j = size, 1, -1 do
            list[i + j - 1] = list[last - size + j]
            list[last - size + j] = nil
          end
        end
        return
      end
    end
    list[#list + 1] = w
    if running then list[#list + 1] = running end
    list[#list + 1] = n
  end
  -- `r` was of one kind, weight and standing and is of another now: put it
  -- where that is, and count it so among `owner`'s. `scope` and `name`: what
  -- its places have before and after the standing. Whether a count changed.
  function O.place(p, owner, r, kind, scope, name)
    local was, w, running = r.kind, r.w, r.running
    local was_active = was and was ~= 'q' and was ~= 'e'
    local is_active = kind and kind ~= 'q' and kind ~= 'e'
    local other = was ~= kind or is_active and (r.at_w ~= w or r.at_running ~= running)
    if not other and r.at_v == r.v then return false end
    local was_open, is_open = was == 'T' or was == 'G', kind == 'T' or kind == 'G'
    local by_step, n = kind == 'T' and 'p' or 'P', #scope + 1
    if was_open and O.BY_GROUP then
      local m = (was == 'T' and 'p' or 'P') .. scope .. struct_pack('>dd', r.at_w, r.at_running)
        .. O.enc_standing(r.at_v, r.seq) .. name
      O.take_out(O.part(p.index, sub(m, 1, n + 16)), m)
    end
    if kind and kind ~= 'a' and kind ~= 'b' then
      local standing = O.enc_standing(r.v, r.seq) .. name
      O.move(p, r, kind .. scope .. standing, n)
      if is_open and O.BY_GROUP then
        local m = by_step .. scope .. struct_pack('>dd', w, running) .. standing
        O.put_in(O.part(p.index, sub(m, 1, n + 16)), m)
      end
    else
      O.move(p, r, false, n)
    end
    if other then
      if O.BY_GROUP then
        if was_active ~= is_active or r.at_w ~= w then
          if was_active then O.tally(owner.weights, -1, r.at_w) end
          if is_active then O.tally(owner.weights, 1, w) end
        end
        if was_open then O.tally(owner.steps, -1, r.at_w, r.at_running) end
        if is_open then O.tally(owner.steps, 1, w, running) end
      end
      if was_active then owner.active = owner.active - 1 end
      if is_active then owner.active = owner.active + 1 end
      if was_open then owner.open = owner.open - 1 end
      if is_open then owner.open = owner.open + 1 end
      if was == 't' or was == 'g' then owner.held_n = owner.held_n - 1 end
      if kind == 't' or kind == 'g' then owner.held_n = owner.held_n + 1 end
    end
    r.kind, r.at_v, r.at_w, r.at_running = kind, r.v, w, running
    return other
  end
  function O.place_g(p, g, kind)
    local was = g.kind
    O.place(p, p, g, kind, '', g.name)
    if was ~= kind then
      if was == 'e' then p.empty = p.empty - 1 end
      if kind == 'e' then p.empty = p.empty + 1 end
    end
  end
end)

O.section('rules', function()
  function O.save(p, r)
    if not r.saved then
      r.saved = true
      p.saved[#p.saved + 1] = r
    end
  end
  function O.catch_up(r, clock)
    if r.held and clock > r.held then
      r.v = max(r.v, clock)
      r.held = clock
    end
  end

  function O.touch_g(p, g)
    if not g.changed then
      g.changed = true
      local list = p.changed_g or {}
      p.changed_g, list[#list + 1] = list, g
      O.save(p, g)
    end
  end
  function O.touch_t(p, t)
    if not t.changed then
      t.changed = true
      local list = p.changed_t or {}
      p.changed_t, list[#list + 1] = list, t
      O.save(p, t)
    end
  end

  function O.place_t(p, t, g, kind)
    if O.place(p, g, t, kind, g.scope, t.id) then O.touch_g(p, g) end
  end
  -- The clock of the tenants a group's compete with: under the weighted
  -- algorithm all do.
  function O.clock_of(p, g) return O.BY_GROUP and g.clock or p.clock end

  -- Note who is held and who is not, for everyone something changed for.
  -- Whatever reads a level comes after it.
  function O.scan(p)
    local list = p.changed_t
    if list then
      p.changed_t = false
      for i = 1, #list do
        local t = list[i]
        t.changed = false
        if not t.gone then
          local g, kind = O.group(p, t.group), false
          if t.waiting > 0 then
            local clock = O.clock_of(p, g)
            O.catch_up(t, clock)
            if t.ready == 0 or (t.cap > 0 and t.running >= t.cap) then
              kind, t.held = 't', t.held or clock
            else
              kind, t.held = 'T', false
            end
          elseif t.running > 0 then
            kind = 'b'
          elseif t.quiet then
            kind = 'q'
          end
          O.place_t(p, t, g, kind)
        end
      end
    end
    list = p.changed_g
    if list then
      p.changed_g = false
      for i = 1, #list do
        local g = list[i]
        g.changed = false
        if not g.gone then
          local kind = false
          if g.waiting > 0 then
            O.catch_up(g, p.clock_g)
            if g.open > 0 then
              kind, g.held = 'G', false
            else
              kind, g.held = 'g', g.held or p.clock_g
            end
          elseif g.running > 0 then
            kind = 'a'
          elseif g.tenants == 0 then
            kind = 'e'
          end
          O.place_g(p, g, kind)
        end
      end
    end
  end

  -- ---- levels: the clock, or the lowest standing of those that can go, if that
  -- is lower.

  function O.level_g(p)
    local low = p.open > 0 and O.low_g(p)
    return low and min(p.clock_g, low) or p.clock_g
  end
  function O.level_t(p, g)
    local clock, low = O.clock_of(p, g), p.waiting > 0 and O.low_t(p, g)
    return low and min(clock, low) or clock
  end
  function O.level_k(p, t)
    return t.ready > 0 and min(t.clock, O.low_k(p, t)) or t.clock
  end

  -- ---- where a key is kept

  function O.lift(p, k)
    if k.at then
      local t = O.tenant(p, k.tenant)
      if k.seat == 'r' then t.ready = t.ready - 1 else t.idle = t.idle - 1 end
      O.touch_t(p, t)
      O.move(p, k, false, 37)
    end
  end
  function O.put(p, k)
    local ready = k.seat == 'r'
    if ready or k.seat == 'i' then
      local t = O.tenant(p, k.tenant)
      if ready then t.ready = t.ready + 1 else t.idle = t.idle + 1 end
      O.touch_t(p, t)
      O.move(p, k, k.seat .. t.id .. O.enc(k.v) .. (ready and k.head or '') .. k.id, 37)
    end
    O.save(p, k)
  end
  function O.seat(p, k)
    O.lift(p, k)
    local clock = O.tenant(p, k.tenant).clock
    O.catch_up(k, clock)
    if k.waiting == 0 then
      k.seat = k.running == 0 and k.seat == 'i' and 'i' or false
      k.held, k.head = false, false
    elseif k.cap > 0 and k.running >= k.cap then
      k.seat, k.held, k.head = 'h', k.held or clock, false
    else
      k.seat, k.held = 'r', false
      k.head = sub(O.first(O.part(p.index, 'l' .. k.id)), 38, 53)
    end
    O.put(p, k)
  end

  -- ---- running

  -- `picked`: it was this one's turn, so the others' credit over it is bounded.
  function O.charge(p, t, k, cost, picked)
    O.lift(p, k)
    local g, owner = O.group(p, t.group), O.tenant(p, k.tenant)
    O.catch_up(g, p.clock_g)
    O.catch_up(t, O.clock_of(p, g))
    O.catch_up(k, owner.clock)
    local w_g, w_t = g.w, t.w
    -- The only one it has runs in the slot everyone is sure of.
    if g.running == 1 and w_g < p.slot_weight then w_g = p.slot_weight end
    if t.running == 1 and w_t < g.slot_weight then w_t = g.slot_weight end
    local began_g, began_t, began_k = g.v, t.v, k.v
    g.v = g.v + cost / w_g
    t.v = t.v + cost / w_t
    k.v = k.v + cost / k.w
    O.touch_g(p, g)
    O.touch_t(p, t)
    if picked and O.BY_GROUP then
      O.bound_credit(p, g, began_g - CREDIT * cost / w_g, began_t - CREDIT * cost / w_t)
    end
    O.seat(p, k)

    local target = owner.ready > 0 and O.low_k(p, owner) or began_k
    if target > owner.clock then
      owner.clock = target
      O.touch_t(p, owner)
      if owner.idle > 0 then O.forget_idle_keys(p, owner) end
    end
    O.scan(p)
    p.clock_g = max(p.clock_g, p.open > 0 and O.low_g(p) or began_g)
    target = p.waiting > 0 and O.low_t(p, g) or began_t
    if O.BY_GROUP then g.clock = max(g.clock, target) else p.clock = max(p.clock, target) end
    if p.empty > 0 then O.forget_empty_groups(p) end
    return {
      ledger = p.ledger, group = g.name, tenant = t.id, key = k.id,
      seq_g = g.seq, seq_t = t.seq, seq_k = k.seq, w_g = w_g, w_t = w_t, w_k = k.w, cost = cost,
    }
  end
  function O.occupy(p, t, k)
    k.running = k.running + 1
    t.running = t.running + 1
    O.touch_t(p, t)
    local g = O.group(p, t.group)
    g.running = g.running + 1
    O.touch_g(p, g)
  end
end)

-- ---- who goes next

O.section('serving', function()
  -- The lowest standing of the groups, of a group's scope, and of a tenant's
  -- keys that can go. `low_t` is nil if none of the tenants can.
  function O.low_g(p) return O.dec(O.first(O.part(p.index, 'G')), 2) end
  function O.low_t(p, g)
    if O.BY_GROUP and g.open == 0 then return nil end
    local m = O.first(O.part(p.index, 'T' .. g.scope))
    return m and O.dec(m, 10) or nil
  end
  function O.low_k(p, t) return O.dec(O.first(O.part(p.index, 'r' .. t.id)), 38) end
  function O.fewer_t(p, t, n)
    O.catch_up(t, O.clock_of(p, O.group(p, t.group)))
    t.waiting = t.waiting - n
    if t.waiting == 0 then t.held = false end
    O.touch_t(p, t)
  end
  function O.fewer_g(p, g, n)
    O.catch_up(g, p.clock_g)
    g.waiting = g.waiting - n
    if g.waiting == 0 then g.held = false end
    O.touch_g(p, g)
  end
  function O.remove(p, k, place, ticket)
    O.take_out(O.part(p.index, 'l' .. k.id), 'l' .. k.id .. place .. ticket)
    k.waiting = k.waiting - 1
    if k.waiting == 0 then p.waiting_keys = p.waiting_keys - 1 end
    local t = O.tenant(p, k.tenant)
    O.fewer_t(p, t, 1)
    O.fewer_g(p, O.group(p, t.group), 1)
    p.waiting = p.waiting - 1
  end
  -- Nobody who waits may stand further below than this, for groups and for the
  -- tenants of `g`. Without parts it was the lowest one that could go that was
  -- served, so only held ones may.
  function O.bound_credit(p, g, least_g, least_t)
    if p.slot_weight > 0 then O.raise_below(p, O.part(p.index, 'G'), 18, least_g, O.group, O.touch_g) end
    if p.held_n > 0 then O.raise_below(p, O.part(p.index, 'g'), 18, least_g, O.group, O.touch_g) end
    if g.slot_weight > 0 then
      O.raise_below(p, O.part(p.index, 'T' .. g.scope), 26, least_t, O.tenant, O.touch_t)
    end
    if g.held_n > 0 then
      O.raise_below(p, O.part(p.index, 't' .. g.scope), 26, least_t, O.tenant, O.touch_t)
    end
  end
  -- Raise those of a set of waiting ones that stand below `least`.
  function O.raise_below(p, at, i, least, of, touch)
    for _, m in ipairs(O.members(at, at.prefix .. O.enc(least))) do
      local r = of(p, sub(m, i))
      if r.v < least then
        r.v = least
        touch(p, r)
      end
    end
  end
  -- `held`: in a slot that was held for it, which never stopped counting.
  function O.serve(p, k, place, ticket, cost, held)
    local t = O.tenant(p, k.tenant)
    O.remove(p, k, place, ticket)
    if not held then O.occupy(p, t, k) end
    return O.charge(p, t, k, cost, not held)
  end
  -- `slots` split by weight among `owner`'s active ones: what is left for those
  -- due one slot or more, and their weights together; 0 and 0 without parts.
  function O.parts_of(slots, owner)
    if owner.active == 0 or slots < owner.active then return 0, 0 end
    local weights, left, total = owner.weights, slots, 0
    for i = 1, #weights, 2 do total = total + weights[i] * weights[i + 1] end
    while true do
      local next_left, next_total = slots, 0
      for i = 1, #weights, 2 do
        local w, n = weights[i], weights[i + 1]
        if left * w < total then next_left = next_left - n else next_total = next_total + w * n end
      end
      if next_left >= left then return left, total end
      left, total = next_left, next_total
    end
  end
  -- The part of one of weight `w`: `sure` of so many slots, `at_most` so many
  -- with the odd one.
  function O.part_for(w, left, total)
    if left * w < total then return 1, 1 end
    if left == 0 then return 0, 0 end
    local part = left * w / total
    return floor(part), ceil(part)
  end
  -- The weight one slot stands for, 0 without parts.
  function O.slot_weight(left, total) return left == 0 and 0 or total / left end
  -- Of `owner`'s that can go the one that goes first: within the whole slots of
  -- its part before within the odd one (`odd` false: that does not count),
  -- before beyond; then by standing and turn. `open` and `by_step` are its
  -- parts of the index, whose members have a name from `i` on.
  function O.first_by_part(p, owner, left, total, odd, open, by_step, scope, i, of)
    local function step(w, running)
      local sure, at_most = O.part_for(w, left, total)
      return running < sure and 0 or (odd and running < at_most) and 1 or 2
    end
    local steps, least = owner.steps, 3
    for j = 1, #steps, 3 do least = min(least, step(steps[j], steps[j + 1])) end
    -- The lowest of all, if it is as early as any.
    local best = of(p, sub(O.first(O.part(p.index, open .. scope)), i))
    if step(best.w, best.running) == least then return best end
    best = nil
    for j = 1, #steps, 3 do
      if step(steps[j], steps[j + 1]) == least then
        local prefix = by_step .. scope .. struct_pack('>dd', steps[j], steps[j + 1])
        local m = O.first(O.part(p.index, prefix))
        if not best or O.before(m, best, i) then best = m end
      end
    end
    return of(p, sub(best, i + 16))
  end
  -- The key that goes next with `slots` to fill, and what a slot stands for
  -- among the groups and in its tenant's group; nil for none.
  function O.next_of(p, slots)
    if p.waiting == 0 then return nil end
    O.scan(p)
    local t, g
    local weight_g, weight_t, sure = 0, 0, 0
    if O.BY_GROUP then
      if p.open == 0 then return nil end
      slots = max(slots, 1)
      if slots < p.active then
        g = O.group(p, sub(O.first(O.part(p.index, 'G')), 18))
      else
        local left, total = O.parts_of(slots, p)
        g = O.first_by_part(p, p, left, total, true, 'G', 'P', '', 18, O.group)
        sure, weight_g = O.part_for(g.w, left, total), O.slot_weight(left, total)
      end
      if sure >= g.active then
        local left, total = O.parts_of(sure, g)
        -- Slots beyond the sure ones come and go, so the odd ones are counted
        -- from those only.
        t = O.first_by_part(p, g, left, total, g.running < sure, 'T', 'p', g.scope, 26, O.tenant)
        weight_t = O.slot_weight(left, total)
      end
    end
    if not t then
      local m = O.first(O.part(p.index, 'T' .. (g and g.scope or 'everyone')))
      if not m then return nil end
      t = O.tenant(p, sub(m, 26))
    end
    local k = O.key_of(p, sub(O.first(O.part(p.index, 'r' .. t.id)), 62))
    return k, g, weight_g, weight_t
  end
  function O.pick(p, slots)
    local k, g, weight_g, weight_t = O.next_of(p, slots)
    if k and g then
      p.slot_weight, g.slot_weight = weight_g, weight_t
      O.save(p, g)
    end
    return k
  end
  -- The oldest request of `k`: its place, and whose it is.
  function O.head(p, k)
    local m = O.first(O.part(p.index, 'l' .. k.id))
    return sub(m, 38, 53), sub(m, 54)
  end
end)

-- ---- billing and forgetting

O.section('ending', function()
  -- Read together the records that are about to be looked at.
  function O.fetch(p, fields)
    local missing = {}
    for i = 1, #fields do
      if p.raw[fields[i]] == nil then missing[#missing + 1] = fields[i] end
    end
    for i = 1, #missing, 1000 do
      local last = min(i + 999, #missing)
      local found = call('HMGET', p.key, unpack(missing, i, last))
      for j = i, last do p.raw[missing[j]] = found[j - i + 1] end
    end
  end
  function O.drop_k(p, t, k)
    t.keys = t.keys - 1
    O.touch_t(p, t)
    k.gone = true
    p.keys[k.id] = false
    O.save(p, k)
  end
  function O.drop_idle(p, t, m)
    local k = O.key_of(p, sub(m, 46))
    O.lift(p, k)
    O.drop_k(p, t, k)
  end
  function O.drop_g(p, g)
    O.place_g(p, g, false)
    g.gone = true
    p.groups[g.name] = false
    O.save(p, g)
  end
  function O.forget_g(p, g)
    if not g.gone and g.tenants == 0 and g.v <= O.level_g(p) then O.drop_g(p, g) end
  end
  function O.forget_empty_groups(p)
    local upto = 'e' .. O.enc(O.level_g(p)) .. '\255'
    for _, found in ipairs(O.members(O.part(p.index, 'e'), upto)) do O.drop_g(p, O.group(p, sub(found, 18))) end
  end
  function O.drop_t(p, t)
    if t.idle > 0 then
      local idle = O.members(O.part(p.index, 'i' .. t.id))
      if idle[2] then
        local fields = {}
        for i = 1, #idle do fields[i] = 'k' .. sub(idle[i], 46) end
        O.fetch(p, fields)
      end
      for i = 1, #idle do O.drop_idle(p, t, idle[i]) end
    end
    local g = O.group(p, t.group)
    O.place_t(p, t, g, false)
    if t.quiet then p.quiet_n = p.quiet_n - 1 end
    p.tenants_n = p.tenants_n - 1
    g.tenants = g.tenants - 1
    O.touch_g(p, g)
    t.gone = true
    p.tenants[t.id] = false
    O.save(p, t)
    O.forget_g(p, g)
  end
  function O.is_alone(p, g)
    if O.BY_GROUP then return g.tenants == 1 end
    return p.tenants_n == 1
  end
  function O.forget_k(p, k)
    if k.waiting > 0 or k.running > 0 or k.seat == 'i' then return end
    local t = O.tenant(p, k.tenant)
    if k.v <= O.level_k(p, t) then
      O.drop_k(p, t, k)
      return
    end
    k.seat = 'i'
    O.put(p, k)
    if t.idle > MAX_IDLE_KEYS then O.drop_idle(p, t, O.first(O.part(p.index, 'i' .. t.id))) end
  end
  function O.forget_idle_keys(p, t)
    local level = O.level_k(p, t)
    for _ = 1, FORGET_PER_GRANT do
      local m = O.first(O.part(p.index, 'i' .. t.id))
      if not m or O.dec(m, 38) > level then return end
      O.drop_idle(p, t, m)
    end
  end
  function O.forget_t(p, t)
    if t.gone or t.quiet or t.waiting > 0 or t.running > 0 or t.idle ~= t.keys then return end
    O.scan(p)
    local g = O.group(p, t.group)
    if O.is_alone(p, g) or t.v <= O.level_t(p, g) then
      O.drop_t(p, t)
      return
    end
    t.quiet = true
    p.quiet_n = p.quiet_n + 1
    O.touch_t(p, t)
    if p.quiet_n > MAX_QUIET then O.evict_quiet(p) end
  end
  -- Change a bill, where those billed still stand as they were placed then.
  function O.settle_bill(p, at, delta)
    if at.ledger ~= p.ledger then return false end
    local g = O.group(p, at.group)
    if g and g.seq == at.seq_g then
      O.catch_up(g, p.clock_g)
      g.v = g.v + delta / at.w_g
      O.touch_g(p, g)
    end
    local t = O.tenant(p, at.tenant)
    if t and t.seq == at.seq_t then
      O.catch_up(t, O.clock_of(p, O.group(p, t.group)))
      t.v = t.v + delta / at.w_t
      O.touch_t(p, t)
    end
    local k = O.key_of(p, at.key)
    if k and k.seq == at.seq_k then
      O.lift(p, k)
      O.catch_up(k, O.tenant(p, k.tenant).clock)
      k.v = k.v + delta / at.w_k
      O.put(p, k)
    end
    return true
  end
  -- How many run under a tenant and a key has changed in the totals.
  function O.recount_t(p, id)
    local t = O.tenant(p, id)
    local running = O.count(O.TOTALS, 't|' .. p.name .. '|' .. id)
    if not t then return end
    if t.quiet then
      if running == 0 then return end
      O.wake(p, t)
    end
    local g = O.group(p, t.group)
    g.running = g.running + running - t.running
    t.running = running
    O.touch_t(p, t)
    O.touch_g(p, g)
    return t
  end
  function O.recount_k(p, id)
    local k = O.key_of(p, id)
    if not k then return end
    k.running = O.count(O.TOTALS, 'k|' .. p.name .. '|' .. id)
    local owner = k.running > 0 and O.tenant(p, k.tenant)
    if owner and owner.quiet then O.wake(p, owner) end
    return k
  end
  function O.recount_one(p, id, key)
    local t, k = O.recount_t(p, id), O.recount_k(p, key)
    if k then
      local owner = O.tenant(p, k.tenant)
      O.seat(p, k)
      O.forget_k(p, k)
      O.forget_t(p, owner)
    end
    if t then O.forget_t(p, t) end
  end
end)

-- ---- who is who, and waiting

O.section('arriving', function()
  function O.wake(p, t)
    if t.quiet then
      t.quiet = false
      p.quiet_n = p.quiet_n - 1
      O.touch_t(p, t)
    end
  end
  -- After a scan.
  function O.raise_t(p, t)
    t.v = max(t.v, O.level_t(p, O.group(p, t.group)))
    t.held = false
    O.touch_t(p, t)
  end
  function O.raise_idle_g(p, g)
    if g.waiting == 0 then
      g.v = max(g.v, O.level_g(p))
      g.held = false
      O.touch_g(p, g)
    end
  end
  function O.raise_k(p, k)
    O.lift(p, k)
    k.v = max(k.v, O.level_k(p, O.tenant(p, k.tenant)))
    k.seat = false
  end
  function O.next_turn(p)
    p.seq = p.seq + 1
    return p.seq
  end
  function O.meta_g(p, name, w)
    local g = O.group(p, name)
    if g then
      if g.w ~= w then
        g.w = w
        O.touch_g(p, g)
      end
      return g
    end
    O.scan(p)
    g = O.as_group(name, O.next_turn(p), w, O.level_g(p), false, 0, 0, 0, 0, 0, 0, 0, 0, {}, {}, false)
    p.groups[name] = g
    O.touch_g(p, g)
    return g
  end
  function O.new_t(p, id, g, w, cap, running)
    O.scan(p)
    local t = O.as_tenant(id, O.next_turn(p), g.name, w, cap, O.level_t(p, g), false, 0, 0, running, 0, 0,
      0, false)
    -- Not counted among the group's yet.
    t.kind = false
    g.tenants = g.tenants + 1
    g.running = g.running + running
    p.tenants_n = p.tenants_n + 1
    p.tenants[id] = t
    O.touch_t(p, t)
    O.touch_g(p, g)
    return t
  end
  function O.new_k(p, id, t, w, cap, running)
    local k = O.as_key(id, O.next_turn(p), t.id, w, cap, O.level_k(p, t), false, 0, running, false, false)
    t.keys = t.keys + 1
    O.touch_t(p, t)
    p.keys[id] = k
    O.save(p, k)
    return k
  end
  -- Record whose a request is; its tenant and key. `m` has the names, weights
  -- and caps it came with.
  function O.meta(p, m)
    local g = O.meta_g(p, m.group, max(m.group_weight, 1))
    local w = max(m.tenant_weight, 1)
    local t = O.tenant(p, m.tenant)
    if t then
      if t.quiet then O.wake(p, t) end
      if t.w ~= w or t.cap ~= m.tenant_cap then
        t.w, t.cap = w, m.tenant_cap
        O.touch_t(p, t)
      end
      if t.group ~= g.name then O.regroup(p, t, g) end
    else
      t = O.new_t(p, m.tenant, g, w, m.tenant_cap, O.count(O.TOTALS, 't|' .. p.name .. '|' .. m.tenant))
    end
    w = max(m.key_weight, 1)
    local k = O.key_of(p, m.key)
    if not k then
      return t, O.new_k(p, m.key, t, w, m.key_cap, O.count(O.TOTALS, 'k|' .. p.name .. '|' .. m.key))
    end
    local recapped = k.cap ~= m.key_cap
    if recapped or k.w ~= w then
      k.w, k.cap = w, m.key_cap
      O.save(p, k)
    end
    if k.tenant ~= t.id then
      O.move_key(p, k, O.tenant(p, k.tenant), t)
    elseif recapped then
      O.seat(p, k)
    end
    return t, k
  end
  function O.start_waiting(p, t)
    O.scan(p)
    O.raise_idle_g(p, O.group(p, t.group))
    O.raise_t(p, t)
  end
  -- `place`: arrival and turn as bytes. `ticket`: whose it is.
  function O.enqueue(p, k, place, ticket)
    local t = O.tenant(p, k.tenant)
    local g = O.group(p, t.group)
    if t.waiting == 0 then O.start_waiting(p, t) end
    if k.waiting == 0 then
      O.raise_k(p, k)
      p.waiting_keys = p.waiting_keys + 1
    end
    O.put_in(O.part(p.index, 'l' .. k.id), 'l' .. k.id .. place .. ticket)
    k.waiting = k.waiting + 1
    t.waiting = t.waiting + 1
    g.waiting = g.waiting + 1
    p.waiting = p.waiting + 1
    O.touch_t(p, t)
    O.touch_g(p, g)
    O.seat(p, k)
  end
  function O.serve_now(p, t, k, cost)
    local g = O.group(p, t.group)
    local raise_tenant = t.waiting == 0 and t.running == 0
    local raise_group = g.waiting == 0 and g.running == 0
    if raise_tenant or raise_group then O.scan(p) end
    if raise_group then O.raise_idle_g(p, g) end
    if raise_tenant then O.raise_t(p, t) end
    if k.waiting == 0 and k.running == 0 then O.raise_k(p, k) end
    O.occupy(p, t, k)
    return O.charge(p, t, k, cost, false)
  end
end)

O.section('seldom', function()
  -- The quiet tenants, those of all scopes.
  function O.quiet_of(p)
    local known, fields, out = {}, {}, {}
    for _, t in pairs(p.tenants) do
      if t and t.quiet then
        known[t.id] = true
        out[#out + 1] = t
      end
    end
    for _, m in ipairs(call('ZRANGEBYLEX', p.index, '[q', '(r')) do
      local id = sub(m, 26)
      if not known[id] and p.tenants[id] == nil then fields[#fields + 1] = 't' .. id end
    end
    O.fetch(p, fields)
    for i = 1, #fields do out[#out + 1] = O.tenant(p, sub(fields[i], 2)) end
    return out
  end
  -- With too many quiet tenants the smallest leads go.
  function O.evict_quiet(p)
    O.scan(p)
    local quiet = O.quiet_of(p)
    local leads, levels = {}, {}
    for i = 1, #quiet do
      local t = quiet[i]
      local g = O.group(p, t.group)
      local scope = g.scope
      levels[scope] = levels[scope] or O.level_t(p, g)
      leads[i] = { t.v - levels[scope], t.seq, t }
    end
    table.sort(leads, function(a, b)
      if a[1] ~= b[1] then return a[1] < b[1] end
      return a[2] < b[2]
    end)
    for i = 1, min(EVICT, #leads) do O.drop_t(p, leads[i][3]) end
  end
  function O.leave(p, k, place, ticket)
    O.remove(p, k, place, ticket)
    O.seat(p, k)
    local t = O.tenant(p, k.tenant)
    O.forget_k(p, k)
    O.forget_t(p, t)
  end
  function O.regroup(p, t, to)
    local waiting, running = t.waiting, t.running
    local from = O.group(p, t.group)
    O.place_t(p, t, from, false)
    t.group = to.name
    O.fewer_g(p, from, waiting)
    from.running = from.running - running
    from.tenants = from.tenants - 1
    -- The level it finds is the others', so it is not counted yet.
    t.waiting = 0
    p.waiting = p.waiting - waiting
    O.touch_t(p, t)
    O.scan(p)
    local v = O.level_t(p, to)
    if waiting > 0 then O.raise_idle_g(p, to) end
    p.waiting = p.waiting + waiting
    to.waiting = to.waiting + waiting
    to.running = to.running + running
    to.tenants = to.tenants + 1
    t.waiting = waiting
    if O.BY_GROUP then
      t.v, t.seq, t.held = v, O.next_turn(p), false
    end
    O.touch_t(p, t)
    O.touch_g(p, to)
    O.scan(p)
    O.forget_g(p, from)
  end
  function O.move_key(p, k, from, to)
    O.wake(p, from)
    O.lift(p, k)
    local waiting = k.waiting
    k.tenant = to.id
    from.keys = from.keys - 1
    local old_group = O.group(p, from.group)
    O.fewer_t(p, from, waiting)
    if waiting > 0 and to.waiting == 0 then O.start_waiting(p, to) end
    O.fewer_g(p, old_group, waiting)
    k.seq = O.next_turn(p)
    to.keys = to.keys + 1
    to.waiting = to.waiting + waiting
    O.touch_t(p, to)
    local g = O.group(p, to.group)
    g.waiting = g.waiting + waiting
    O.touch_g(p, g)
    k.v, k.held, k.seat = O.level_k(p, to), false, false
    O.seat(p, k)
    O.forget_t(p, from)
  end
  function O.bill_now(p, id, key, amount)
    local t = O.tenant(p, id)
    if not t then return end
    local g, k = O.group(p, t.group), O.key_of(p, key)
    if k and k.tenant ~= id then k = false end
    O.settle_bill(p, {
      ledger = p.ledger, group = g.name, tenant = id, key = key,
      seq_g = g.seq, seq_t = t.seq, seq_k = k and k.seq or 0,
      w_g = g.w, w_t = t.w, w_k = k and k.w or 1,
    }, amount)
  end
  -- As `recount_one`, for several.
  function O.recount(p, tenants, keys)
    local ts, ks, owners = {}, {}, {}
    local function by_seq(a, b) return a.seq < b.seq end
    for i = 1, #tenants do ts[#ts + 1] = O.recount_t(p, tenants[i]) end
    for i = 1, #keys do ks[#ks + 1] = O.recount_k(p, keys[i]) end
    table.sort(ts, by_seq)
    table.sort(ks, by_seq)
    for i = 1, #ks do O.seat(p, ks[i]) end
    for i = 1, #ks do owners[i] = O.tenant(p, ks[i].tenant) end
    for i = 1, #ks do
      if not ks[i].gone then O.forget_k(p, ks[i]) end
    end
    for i = 1, #owners do O.forget_t(p, owners[i]) end
    for i = 1, #ts do O.forget_t(p, ts[i]) end
  end
end)
