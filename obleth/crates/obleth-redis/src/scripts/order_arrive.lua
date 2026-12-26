local a = O.read_arrived()
local refused = O.begin()
if refused then return { refused } end
local calm = not O.touched[1]
local pool, waiters = a.pool, a.waiters
O.touch(pool)
O.prefetch(O.TOTALS, O.with_sibling(pool, a.running))
local p = O.pool_of(pool, a.records)

-- One request that finds nobody waiting and room.
if #waiters == 1 and calm and O.is_calm(pool, p) and not O.has_offers() and O.serve_at_once(a, p, waiters[1]) then
  O.told[1] = pool
  local out = O.answer()
  O.flush()
  return out
end

O.define('rules')
O.define('placing')
O.define('arriving')
O.take_in(a)
O.finish()
local out = O.answer()
O.flush()
return out
