local changed, waited = {}, {}
for i = 1, O.number() do changed[i] = { O.text(), O.read_limits() } end
for i = 1, O.number() do waited[i] = O.text() end
local starving_ms = O.number()
local refused = O.begin()
if refused then return { refused } end
for _, c in ipairs(changed) do
  local p = O.pool_of(c[1])
  if p then
    O.set_limits(p, c[2])
    O.touch(c[1])
  end
end
for _, pool in ipairs(waited) do
  if O.pool_of(pool) then
    O.touch(pool)
    O.set_count(O.TOTALS, 'wa|' .. pool, now + starving_ms)
    for _, id in ipairs(call('ZRANGE', O.HOLDS .. ':' .. pool, 0, -1)) do
      if O.held_until(id) then O.free_hold(id) end
    end
  end
end
O.finish()
local out = O.answer()
O.flush()
return out
