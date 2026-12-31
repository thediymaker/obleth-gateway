-- Everything a gateway has to say (`ClusterOrder::exchange`).
local ended, gone, arrived = {}, {}, {}
for i = 1, O.args('n') do ended[i] = O.read_ended() end
for i = 1, O.args('n') do gone[i] = O.args('n') end
for i = 1, O.args('n') do arrived[i] = O.read_arrived() end
local refused = O.begin()
if refused then return { refused } end

-- Read together what will be needed one by one.
local counts, held, pools = {}, {}, {}
local function of_pool(name, fields)
  local known = pools[name]
  if not known then
    known = {}
    pools[name] = known
    O.with_sibling(name, counts)
  end
  for i = 1, #fields do O.push_new(known, fields[i]) end
end
for i = 1, #ended do
  local r = ended[i]
  of_pool(r.pool, { 'g' .. r.at.group, 't' .. r.id, 'k' .. r.key })
  for j = 1, #r.own do
    O.push_new(counts, r.own[j])
    O.push_new(held, r.own[j])
  end
end
for i = 1, #arrived do
  local a = arrived[i]
  of_pool(a.pool, a.records)
  for j = 1, #a.running do O.push_new(counts, a.running[j]) end
end
if counts[1] then O.prefetch(O.TOTALS, counts) end
if held[1] then O.prefetch(O.HELD .. O.caller, held) end
for name, fields in pairs(pools) do
  local p = O.pools[name]
  -- One that something ran out in has been read already.
  if p == nil then O.pool_of(name, fields) elseif p then O.fetch(p, fields) end
end

-- Whether all of it goes the short way: then nobody is to be served, nor is
-- there anything to collect.
local all_calm = (ended[1] or arrived[1]) and not gone[1] and not O.touched[1] and not O.has_offers()
if gone[1] then O.let_go(gone) end
for i = 1, #ended do
  local r = ended[i]
  local p, bill = O.pool_of(r.pool), O.price(r)
  O.touch(r.pool)
  if not (p and O.is_calm(r.pool, p) and O.end_at_once(r, p, bill, false)) then
    all_calm = false
    O.define('rules')
    O.define('ending')
    O.end_one(r, bill)
  end
end
for i = 1, #arrived do
  local a = arrived[i]
  O.touch(a.pool)
  local first = 1
  while a.waiters[first] do
    local p = O.pool_of(a.pool)
    if not (O.is_calm(a.pool, p) and O.serve_at_once(a, p, a.waiters[first])) then break end
    first = first + 1
  end
  if a.waiters[first] or not a.waiters[1] then
    all_calm = false
    O.define('rules')
    O.define('placing')
    O.define('arriving')
    O.take_in(a, first)
  end
end
if all_calm then O.told = O.touched else O.finish() end
local out = O.answer()
O.flush()
return out
