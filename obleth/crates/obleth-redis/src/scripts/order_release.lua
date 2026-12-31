local r = O.read_ended()
local refused = O.begin()
if refused then return { refused } end
local calm = not O.touched[1]
local pool, own, at = r.pool, r.own, r.at
O.touch(pool)
local mine = O.HELD .. O.caller
O.prefetch(O.TOTALS, O.with_sibling(pool, { unpack(own) }))
O.prefetch(mine, own)
local p = O.pool_of(pool, { 'g' .. at.group, 't' .. r.id, 'k' .. r.key })
local bill = O.price(r)

if calm and p and O.is_calm(pool, p) and not O.has_offers() and O.end_at_once(r, p, bill, true) then
  O.told[1] = pool
  local out = O.answer()
  O.flush()
  return out
end

O.define('rules')
O.end_one(r, bill)
O.finish()
local out = O.answer()
O.flush()
return out
