-- The order of one pool, function by function as `PoolOrder` in
-- obleth-fairshare's order.rs, whose text says why. Here every set of
-- waiting, held and quiet records is an index kept by scan(), so that a
-- grant does not read everyone who waits.
--
-- `order:<pool>` is a hash of packed records: `#` the pool, `c` its limits,
-- `g<name>`, `t<id>` and `k<id>` its groups, tenants and keys.
-- `index:<pool>` is a sorted set of all their places, told apart by the
-- first byte (standing and turn as bytes that sort like the numbers):
--   G g a e  groups with one that can go, with all held, only running, empty
--   T t b q  tenants likewise, by scope; quiet ones kept for their lead
--   r i      a tenant's keys that wait and can go, and idle ones
--   l        a key's waiting requests, oldest first
O.pools = {}
O.CREDIT, O.FORGET_PER_GRANT = 8, 16
O.MAX_IDLE_KEYS, O.MAX_QUIET, O.EVICT = 512, 512, 64
O.ONE_SCOPE = O.enc(0)

-- The pool's record, false for none. `fields` are records soon needed.
function O.pool_of(name, fields)
  local p = O.pools[name]
  if p ~= nil then return p end
  local key = O.ORDER .. 'order:' .. name
  local found = call('HMGET', key, '#', 'c', unpack(fields or {}))
  if not found[1] then
    O.pools[name] = false
    return false
  end
  p = {
    name = name, key = key, index = O.ORDER .. 'index:' .. name, raw = {},
    groups = {}, tenants = {}, keys = {}, saved = {}, changed_t = {}, changed_g = {},
    stored = found[1], limits = found[2],
  }
  p.ledger, p.seq, p.arrivals, p.seeded, p.clock_g, p.clock, p.slot_weight,
    p.waiting, p.waiting_keys, p.active, p.open, p.held_n, p.empty, p.tenants_n,
    p.quiet_n = unpack_all(found[1])
  p.cap, p.model_cap, p.floor, p.global_cap, p.global_share = unpack_all(found[2])
  for i = 1, #(fields or {}) do p.raw[fields[i]] = found[i + 2] end
  O.pools[name] = p
  return p
end
function O.raw(p, field)
  local s = p.raw[field]
  if s == nil then
    s = call('HGET', p.key, field)
    p.raw[field] = s
  end
  return s
end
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

function O.catch_up(r, clock)
  if r.held and clock > r.held then
    r.v = max(r.v, clock)
    r.held = clock
  end
end

-- ---- records

function O.save(p, r)
  if not r.saved then
    r.saved = true
    p.saved[#p.saved + 1] = r
  end
end
function O.touch_g(p, g)
  if not g.changed then
    g.changed = true
    p.changed_g[#p.changed_g + 1] = g
  end
  O.save(p, g)
end
function O.touch_t(p, t)
  if not t.changed then
    t.changed = true
    p.changed_t[#p.changed_t + 1] = t
  end
  O.save(p, t)
end

function O.group(p, name)
  local g = p.groups[name]
  if g == nil then
    local s = O.raw(p, 'g' .. name)
    g = false
    if s then
      g = { field = 'g' .. name, name = name }
      g.seq, g.w, g.v, g.held, g.clock, g.slot_weight, g.waiting, g.running,
        g.tenants, g.active, g.open, g.held_n, g.at = unpack_all(s)
      g.kind, g.at_v = g.at and sub(g.at, 1, 1), g.v
    end
    p.groups[name] = g
  end
  return g
end
function O.tenant(p, id)
  local t = p.tenants[id]
  if t == nil then
    local s = O.raw(p, 't' .. id)
    t = false
    if s then
      t = { field = 't' .. id, id = id }
      t.seq, t.group, t.w, t.cap, t.v, t.held, t.clock, t.waiting, t.running,
        t.keys, t.idle, t.ready, t.at = unpack_all(s)
      t.kind, t.at_v = t.at and sub(t.at, 1, 1), t.v
      t.quiet = t.kind == 'q'
    end
    p.tenants[id] = t
  end
  return t
end
-- seat: 'r' in line, 'h' held, 'i' idle, false for none.
function O.key_of(p, id)
  local k = p.keys[id]
  if k == nil then
    local s = O.raw(p, 'k' .. id)
    k = false
    if s then
      k = { field = 'k' .. id, id = id }
      k.seq, k.tenant, k.w, k.cap, k.v, k.held, k.waiting, k.running, k.seat, k.at = unpack_all(s)
      k.head = k.seat == 'r' and sub(k.at, 46, 61)
    end
    p.keys[id] = k
  end
  return k
end

-- ---- indexes

-- How long the prefix of a part is, by its first byte.
O.WIDTH = { G = 1, g = 1, a = 1, e = 1, T = 9, t = 9, b = 9, q = 9, r = 37, i = 37 }
-- `to`: the member it is to have, or false.
function O.move(p, r, to)
  local at = r.at
  if at == to then return end
  if at then O.take_out(O.part(p.index, sub(at, 1, O.WIDTH[sub(at, 1, 1)])), at) end
  if to then O.put_in(O.part(p.index, sub(to, 1, O.WIDTH[sub(to, 1, 1)])), to) end
  r.at = to
end
-- The tenants of a group that compete with each other, as bytes; under the
-- weighted algorithm all do.
function O.scope(g)
  if not g.scope then g.scope = O.BY_GROUP and O.enc(g.seq) or O.ONE_SCOPE end
  return g.scope
end
O.IS_ACTIVE = { G = true, g = true, a = true, T = true, t = true, b = true }
-- `r` changed from one kind to another: count it among `owner`'s.
function O.recount_kinds(owner, was, kind)
  if was == 'T' or was == 'G' then owner.open = owner.open - 1 end
  if was == 't' or was == 'g' then owner.held_n = owner.held_n - 1 end
  if kind == 'T' or kind == 'G' then owner.open = owner.open + 1 end
  if kind == 't' or kind == 'g' then owner.held_n = owner.held_n + 1 end
  if O.IS_ACTIVE[was] ~= O.IS_ACTIVE[kind] then
    owner.active = owner.active + (O.IS_ACTIVE[kind] and 1 or -1)
    owner.list = nil
  end
end

function O.place_t(p, t, g, kind)
  local was = t.kind
  if was ~= kind or t.at_v ~= t.v then
    O.move(p, t, kind and kind .. O.scope(g) .. O.enc(t.v) .. O.enc(t.seq) .. t.id)
    t.at_v = t.v
  end
  if was ~= kind then
    O.recount_kinds(g, was, kind)
    t.kind = kind
    O.touch_g(p, g)
  end
end
function O.place_g(p, g, kind)
  local was = g.kind
  if was ~= kind or g.at_v ~= g.v then
    O.move(p, g, kind and kind .. O.enc(g.v) .. O.enc(g.seq) .. g.name)
    g.at_v = g.v
  end
  if was ~= kind then
    O.recount_kinds(p, was, kind)
    if was == 'e' then p.empty = p.empty - 1 end
    if kind == 'e' then p.empty = p.empty + 1 end
    g.kind = kind
  end
end
function O.clock_of(p, g) return O.BY_GROUP and g.clock or p.clock end

-- Note who is held and who is not, for everyone something changed for.
-- Whatever reads a level comes after it.
function O.scan(p)
  local list = p.changed_t
  if #list > 0 then
    p.changed_t = {}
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
  if #list > 0 then
    p.changed_g = {}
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

-- The lowest standing of the groups, of a group's scope, and of a tenant's
-- keys that can go, or nil; and the levels.
function O.low_g(p)
  if p.open == 0 then return nil end
  return O.dec(O.first(O.part(p.index, 'G')), 2)
end
function O.low_t(p, g)
  if O.BY_GROUP and g.open == 0 then return nil end
  local m = O.first(O.part(p.index, 'T' .. O.scope(g)))
  return m and O.dec(m, 10) or nil
end
function O.low_k(p, t)
  if t.ready == 0 then return nil end
  return O.dec(O.first(O.part(p.index, 'r' .. t.id)), 38)
end
function O.level_g(p) return min(p.clock_g, O.low_g(p) or p.clock_g) end
function O.level_t(p, g)
  local clock = O.clock_of(p, g)
  return min(clock, O.low_t(p, g) or clock)
end
function O.level_k(p, t) return min(t.clock, O.low_k(p, t) or t.clock) end

-- ---- where a key is kept

function O.lift(p, k)
  if k.at then
    local t = O.tenant(p, k.tenant)
    if k.seat == 'r' then t.ready = t.ready - 1 else t.idle = t.idle - 1 end
    O.touch_t(p, t)
    O.move(p, k, false)
  end
end
function O.put(p, k)
  local ready = k.seat == 'r'
  if ready or k.seat == 'i' then
    local t = O.tenant(p, k.tenant)
    if ready then t.ready = t.ready + 1 else t.idle = t.idle + 1 end
    O.touch_t(p, t)
    O.move(p, k, k.seat .. t.id .. O.enc(k.v) .. (ready and k.head or '') .. k.id)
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

-- ---- forgetting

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
  if p.empty == 0 then return end
  local upto = 'e' .. O.enc(O.level_g(p)) .. '\255'
  for _, found in ipairs(O.members(O.part(p.index, 'e'), upto)) do O.drop_g(p, O.group(p, sub(found, 18))) end
end
function O.drop_t(p, t)
  if t.idle > 0 then
    local idle = O.members(O.part(p.index, 'i' .. t.id))
    local fields = {}
    for i = 1, #idle do fields[i] = 'k' .. sub(idle[i], 46) end
    O.fetch(p, fields)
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
  if t.idle > O.MAX_IDLE_KEYS then O.drop_idle(p, t, O.first(O.part(p.index, 'i' .. t.id))) end
end
function O.forget_idle_keys(p, t)
  if t.idle == 0 then return end
  local level = O.level_k(p, t)
  for _ = 1, O.FORGET_PER_GRANT do
    local m = O.first(O.part(p.index, 'i' .. t.id))
    if not m or O.dec(m, 38) > level then return end
    O.drop_idle(p, t, m)
  end
end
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
    local scope = O.scope(g)
    levels[scope] = levels[scope] or O.level_t(p, g)
    leads[i] = { t.v - levels[scope], t.seq, t }
  end
  table.sort(leads, function(a, b)
    if a[1] ~= b[1] then return a[1] < b[1] end
    return a[2] < b[2]
  end)
  for i = 1, min(O.EVICT, #leads) do O.drop_t(p, leads[i][3]) end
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
  if p.quiet_n > O.MAX_QUIET then O.evict_quiet(p) end
end
function O.wake(p, t)
  if t.quiet then
    t.quiet = false
    p.quiet_n = p.quiet_n - 1
    O.touch_t(p, t)
  end
end

-- ---- waiting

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
function O.start_waiting(p, t)
  O.scan(p)
  O.raise_idle_g(p, O.group(p, t.group))
  O.raise_t(p, t)
end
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
function O.remove(p, k, place, ticket)
  O.take_out(O.part(p.index, 'l' .. k.id), 'l' .. k.id .. place .. ticket)
  k.waiting = k.waiting - 1
  if k.waiting == 0 then p.waiting_keys = p.waiting_keys - 1 end
  local t = O.tenant(p, k.tenant)
  O.fewer_t(p, t, 1)
  O.fewer_g(p, O.group(p, t.group), 1)
  p.waiting = p.waiting - 1
end
function O.leave(p, k, place, ticket)
  O.remove(p, k, place, ticket)
  O.seat(p, k)
  local t = O.tenant(p, k.tenant)
  O.forget_k(p, k)
  O.forget_t(p, t)
end

-- ---- who is who

function O.next_turn(p)
  p.seq = p.seq + 1
  return p.seq
end
function O.meta_g(p, name, w)
  local g = O.group(p, name)
  if g then
    if g.w ~= w then
      g.w = w
      O.save(p, g)
      p.split = nil
    end
    return g
  end
  O.scan(p)
  g = {
    field = 'g' .. name, name = name, w = w, v = O.level_g(p), held = false, clock = 0,
    slot_weight = 0, waiting = 0, running = 0, tenants = 0, active = 0, open = 0, held_n = 0,
    kind = false, at = false,
  }
  g.seq = O.next_turn(p)
  p.groups[name] = g
  O.touch_g(p, g)
  return g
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
function O.new_t(p, id, g, w, cap, running)
  O.scan(p)
  local t = {
    field = 't' .. id, id = id, group = g.name, w = w, cap = cap, v = O.level_t(p, g), held = false,
    clock = 0, waiting = 0, running = running, keys = 0, idle = 0, ready = 0, kind = false,
    quiet = false, at = false,
  }
  t.seq = O.next_turn(p)
  g.tenants = g.tenants + 1
  g.running = g.running + running
  p.tenants_n = p.tenants_n + 1
  p.tenants[id] = t
  O.touch_t(p, t)
  O.touch_g(p, g)
  return t
end
function O.new_k(p, id, t, w, cap, running)
  local k = {
    field = 'k' .. id, id = id, tenant = t.id, w = w, cap = cap, v = O.level_k(p, t), held = false,
    waiting = 0, running = running, seat = false, head = false, at = false,
  }
  k.seq = O.next_turn(p)
  t.keys = t.keys + 1
  O.touch_t(p, t)
  p.keys[id] = k
  O.save(p, k)
  return k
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
-- Record whose a request is; its tenant and key. `m` has the names, weights
-- and caps it came with.
function O.meta(p, m)
  local g = O.meta_g(p, m.group, max(m.group_weight, 1))
  local w = max(m.tenant_weight, 1)
  local t = O.tenant(p, m.tenant)
  if t then
    O.wake(p, t)
    if t.w ~= w or t.cap ~= m.tenant_cap then
      t.w, t.cap = w, m.tenant_cap
      O.touch_t(p, t)
      O.group(p, t.group).split = nil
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

-- ---- running

function O.billed_weight(w, running, slot_weight)
  if running == 1 and w < slot_weight then return slot_weight end
  return w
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
-- `picked`: it was this one's turn, so the others' credit over it is bounded.
function O.charge(p, t, k, cost, picked)
  O.lift(p, k)
  local g, owner = O.group(p, t.group), O.tenant(p, k.tenant)
  O.catch_up(g, p.clock_g)
  O.catch_up(t, O.clock_of(p, g))
  O.catch_up(k, owner.clock)
  local at = {
    ledger = p.ledger, group = g.name, tenant = t.id, key = k.id,
    seq_g = g.seq, seq_t = t.seq, seq_k = k.seq,
    w_g = O.billed_weight(g.w, g.running, p.slot_weight),
    w_t = O.billed_weight(t.w, t.running, g.slot_weight),
    w_k = k.w, cost = cost,
  }
  local began_g, began_t, began_k = g.v, t.v, k.v
  g.v = g.v + cost / at.w_g
  t.v = t.v + cost / at.w_t
  k.v = k.v + cost / at.w_k
  O.touch_g(p, g)
  O.touch_t(p, t)
  if picked and O.BY_GROUP then
    -- Without parts it was the lowest one that could go, so only held ones
    -- may stand lower.
    local least = began_g - O.CREDIT * cost / at.w_g
    if p.slot_weight > 0 then O.raise_below(p, O.part(p.index, 'G'), 18, least, O.group, O.touch_g) end
    if p.held_n > 0 then O.raise_below(p, O.part(p.index, 'g'), 18, least, O.group, O.touch_g) end
    least = began_t - O.CREDIT * cost / at.w_t
    if g.slot_weight > 0 then
      O.raise_below(p, O.part(p.index, 'T' .. O.scope(g)), 26, least, O.tenant, O.touch_t)
    end
    if g.held_n > 0 then
      O.raise_below(p, O.part(p.index, 't' .. O.scope(g)), 26, least, O.tenant, O.touch_t)
    end
  end
  O.put(p, k)
  O.seat(p, k)

  local target = O.low_k(p, owner) or began_k
  if target > owner.clock then
    owner.clock = target
    O.touch_t(p, owner)
    O.forget_idle_keys(p, owner)
  end
  O.scan(p)
  p.clock_g = max(p.clock_g, O.low_g(p) or began_g)
  target = O.low_t(p, g) or began_t
  if O.BY_GROUP then g.clock = max(g.clock, target) else p.clock = max(p.clock, target) end
  O.forget_empty_groups(p)
  return at
end
function O.occupy(p, t, k)
  k.running = k.running + 1
  t.running = t.running + 1
  O.touch_t(p, t)
  local g = O.group(p, t.group)
  g.running = g.running + 1
  O.touch_g(p, g)
end
-- `held`: in a slot that was held for it, which never stopped counting.
function O.serve(p, k, place, ticket, cost, held)
  local t = O.tenant(p, k.tenant)
  O.remove(p, k, place, ticket)
  if not held then O.occupy(p, t, k) end
  return O.charge(p, t, k, cost, not held)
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

function O.by_seq(a, b) return a.seq < b.seq end
-- How many run under these tenants and keys has changed in the totals.
function O.recount(p, tenants, keys)
  local ts, ks = {}, {}
  for i = 1, #tenants do
    local t = O.tenant(p, tenants[i])
    local running = O.count(O.TOTALS, 't|' .. p.name .. '|' .. tenants[i])
    if t and running > 0 then O.wake(p, t) end
    if t and not t.quiet then
      local g = O.group(p, t.group)
      g.running = g.running + running - t.running
      t.running = running
      O.touch_t(p, t)
      O.touch_g(p, g)
      ts[#ts + 1] = t
    end
  end
  table.sort(ts, O.by_seq)
  for i = 1, #keys do
    local k = O.key_of(p, keys[i])
    if k then
      k.running = O.count(O.TOTALS, 'k|' .. p.name .. '|' .. keys[i])
      ks[#ks + 1] = k
      if k.running > 0 then O.wake(p, O.tenant(p, k.tenant)) end
    end
  end
  table.sort(ks, O.by_seq)
  local owners = {}
  for i = 1, #ks do O.seat(p, ks[i]) end
  for i = 1, #ks do owners[i] = O.tenant(p, ks[i].tenant) end
  for i = 1, #ks do
    if not ks[i].gone then O.forget_k(p, ks[i]) end
  end
  for i = 1, #owners do O.forget_t(p, owners[i]) end
  for i = 1, #ts do O.forget_t(p, ts[i]) end
end

-- ---- who goes next

-- `slots` split among `rs` by weight: what is left for those due one slot or
-- more, and their weights together; 0 and 0 without parts.
function O.parts_of(slots, rs)
  if #rs == 0 or slots < #rs then return 0, 0 end
  local left, total = slots, 0
  for i = 1, #rs do total = total + rs[i].w end
  while true do
    local next_left, next_total = slots, 0
    for i = 1, #rs do
      local w = rs[i].w
      if left * w < total then next_left = next_left - 1 else next_total = next_total + w end
    end
    if next_left >= left then return left, total end
    left, total = next_left, next_total
  end
end
-- Give each its part of `slots`: `sure` of so many, `at_most` so many with
-- the odd one. `owner` keeps who they are, and for how many slots it was.
function O.split(owner, slots, rs)
  if owner.list == rs and owner.split == slots then return end
  local left, total = O.parts_of(slots, rs)
  for i = 1, #rs do
    local r = rs[i]
    if left * r.w < total then
      r.sure, r.at_most = 1, 1
    elseif left == 0 then
      r.sure, r.at_most = 0, 0
    else
      local part = left * r.w / total
      r.sure, r.at_most = floor(part), ceil(part)
    end
  end
  owner.list, owner.split = rs, slots
  owner.weight_of_a_slot = left == 0 and 0 or total / left
end
-- The active ones among `owner`'s, whose kinds are `open`, `held` and `busy`
-- and whose names start at `i`.
function O.active_of(p, owner, open, held, busy, scope, i, letter, of)
  if owner.list then return owner.list end
  local fields, out = {}, {}
  local function read(kind, n)
    if n == 0 then return end
    for _, m in ipairs(O.members(O.part(p.index, kind .. scope))) do
      fields[#fields + 1] = letter .. sub(m, i)
    end
  end
  read(open, owner.open)
  read(held, owner.held_n)
  read(busy, owner.active - owner.open - owner.held_n)
  O.fetch(p, fields)
  for j = 1, #fields do out[j] = of(p, sub(fields[j], 2)) end
  return out
end
-- Of those of one kind the one that goes first: within the whole slots of its
-- part before within the odd one (`odd` false: that does not count), before
-- beyond; then by standing and turn.
function O.first_by_part(rs, kind, odd)
  local best, step
  for i = 1, #rs do
    local r = rs[i]
    if r.kind == kind then
      local running = r.running
      local s = running < r.sure and 0 or (odd and running < r.at_most) and 1 or 2
      if not best or s < step or (s == step and (r.v < best.v or (r.v == best.v and r.seq < best.seq))) then
        best, step = r, s
      end
    end
  end
  return best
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
      local rs = O.active_of(p, p, 'G', 'g', 'a', '', 18, 'g', O.group)
      O.split(p, slots, rs)
      g = O.first_by_part(rs, 'G', true)
      sure, weight_g = g.sure, p.weight_of_a_slot
    end
    if sure >= g.active then
      local rs = O.active_of(p, g, 'T', 't', 'b', O.scope(g), 26, 't', O.tenant)
      O.split(g, sure, rs)
      -- Slots beyond the sure ones come and go, so the odd ones are counted
      -- from those only.
      t = O.first_by_part(rs, 'T', g.running < sure)
      weight_t = g.weight_of_a_slot
    end
  end
  if not t then
    local m = O.first(O.part(p.index, 'T' .. (g and O.scope(g) or O.ONE_SCOPE)))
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
