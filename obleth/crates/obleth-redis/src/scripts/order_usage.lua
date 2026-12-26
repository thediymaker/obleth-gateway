local pool, ids, keys = O.args('t'), {}, {}
for i = 1, O.args('n') do ids[i] = O.args('t') end
for i = 1, O.args('n') do keys[i] = O.args('t') end
local r, p = O.price_of(pool), O.pool_of(pool)
if not p then return { now, 0, '0', '0', O.exact(r[1]), O.exact(r[2]), 0, 0, 0 } end
-- By what the order was made by, which may not be what the caller goes by now:
-- the first call that changes anything then starts another.
O.BY_GROUP = (O.unpack_shared(call('HGET', O.LINES, '#')).algorithm or ARGV[5]) == 'h'
local function standing(r, clock)
  O.catch_up(r, clock)
  return O.exact(r.v)
end
local groups, seen, tenants, own = {}, {}, {}, {}
for _, id in ipairs(ids) do
  local t = O.tenant(p, id)
  if t then
    local g = O.group(p, t.group)
    tenants[#tenants + 1] = { id, t.group, t.w, standing(t, O.BY_GROUP and g.clock or p.clock), O.exact(t.clock),
      t.waiting, t.running }
    if not seen[g.name] then
      seen[g.name] = true
      groups[#groups + 1] = { g.name, g.w, standing(g, p.clock_g), O.exact(g.clock), g.waiting, g.running }
    end
  end
end
for _, id in ipairs(keys) do
  local k = O.key_of(p, id)
  if k then
    own[#own + 1] = { id, k.tenant, k.w, standing(k, O.tenant(p, k.tenant).clock), k.waiting, k.running }
  end
end
local out = { now, p.ledger, O.exact(p.clock_g), O.exact(p.clock), O.exact(r[1]), O.exact(r[2]) }
for _, list in ipairs({ groups, tenants, own }) do
  out[#out + 1] = #list
  for _, row in ipairs(list) do
    for _, x in ipairs(row) do out[#out + 1] = x end
  end
end
return out
