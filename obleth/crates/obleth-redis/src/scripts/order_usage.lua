local pool, ids, keys = O.args('t'), {}, {}
for i = 1, O.args('n') do ids[i] = O.args('t') end
for i = 1, O.args('n') do keys[i] = O.args('t') end
local r, p = O.price_of(pool), O.pool_of(pool)
local slots = O.count(O.TOTALS, 'p|' .. pool)
local out = { now, p and p.ledger or 0, O.exact(p and p.clock_g or 0), O.exact(p and p.clock or 0),
  O.exact(r[1]), O.exact(r[2]), slots, O.is_background(pool) and O.count(O.TOTALS, 'n|' .. pool) or slots,
  p and p.waiting or 0, p and p.waiting_keys or 0, O.exact(r[3]), O.exact(r[4]) }
if not p then
  for i = 1, 3 do out[#out + 1] = 0 end
  return out
end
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
for _, list in ipairs({ groups, tenants, own }) do
  out[#out + 1] = #list
  for _, row in ipairs(list) do
    for _, x in ipairs(row) do out[#out + 1] = x end
  end
end
return out
