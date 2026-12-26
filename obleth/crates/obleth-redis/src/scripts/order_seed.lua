local pool, limits = O.text(), O.read_limits()
local groups, tenants, keys = {}, {}, {}
for i = 1, O.number() do groups[i] = { name = O.text(), w = O.number(), lead = O.number() } end
for i = 1, O.number() do
  tenants[i] = { id = O.text(), group = O.text(), w = O.number(), cap = O.number(), lead = O.number() }
end
for i = 1, O.number() do
  keys[i] = { id = O.text(), tenant = O.text(), w = O.number(), cap = O.number(), lead = O.number() }
end
-- Start from what another ledger knew: `PoolOrder::seed`.
local function seed_order(p)
  local function running(kind, id) return O.count(O.TOTALS, kind .. '|' .. p.name .. '|' .. id) end
  for _, s in ipairs(groups) do
    if not O.group(p, s.name) then O.meta_g(p, s.name, max(s.w, 1)) end
  end
  for _, s in ipairs(tenants) do
    local g = O.group(p, s.group)
    if g and not O.tenant(p, s.id) then O.new_t(p, s.id, g, max(s.w, 1), s.cap, running('t', s.id)) end
  end
  for _, s in ipairs(keys) do
    local t = O.tenant(p, s.tenant)
    if t and not O.key_of(p, s.id) then
      O.wake(p, t)
      O.new_k(p, s.id, t, max(s.w, 1), s.cap, running('k', s.id))
    end
  end

  -- Every level is read before anyone is raised.
  O.scan(p)
  local level, ts, ks, quiet = O.level_g(p), {}, {}, {}
  for _, s in ipairs(tenants) do
    local t = O.tenant(p, s.id)
    if t then ts[#ts + 1] = { t, O.level_t(p, O.group(p, t.group)) + s.lead } end
  end
  for _, s in ipairs(keys) do
    local k = O.key_of(p, s.id)
    if k and k.tenant == s.tenant then
      ks[#ks + 1] = { k, O.level_k(p, O.tenant(p, k.tenant)) + s.lead }
    end
  end
  for _, s in ipairs(groups) do
    local g = O.group(p, s.name)
    O.catch_up(g, p.clock_g)
    g.v = max(g.v, level + s.lead)
    O.touch_g(p, g)
  end
  for i, s in ipairs(ts) do
    local t = s[1]
    O.wake(p, t)
    O.catch_up(t, O.clock_of(p, O.group(p, t.group)))
    t.v = max(t.v, s[2])
    O.touch_t(p, t)
    quiet[i] = t
  end
  for _, s in ipairs(ks) do
    local k = s[1]
    O.lift(p, k)
    O.catch_up(k, O.tenant(p, k.tenant).clock)
    k.v = max(k.v, s[2])
    O.put(p, k)
  end

  for _, s in ipairs(ks) do
    if not s[1].gone then O.forget_k(p, s[1]) end
  end
  for _, s in ipairs(keys) do quiet[#quiet + 1] = O.tenant(p, s.tenant) or nil end
  for _, t in ipairs(quiet) do O.forget_t(p, t) end
  O.scan(p)
  O.forget_empty_groups(p)
end

local refused = O.begin()
if refused then return { refused } end
O.touch(pool)
local p = O.make_pool(pool, limits)
local took = not p.seeded
if took then
  p.seeded = true
  seed_order(p)
end
O.finish()
local out = O.answer(p.ledger, took)
O.flush()
return out
