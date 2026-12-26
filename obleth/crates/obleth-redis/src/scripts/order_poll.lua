local changed, waited = {}, {}
for i = 1, O.args('n') do changed[i] = { O.args('t'), { O.args('nnnnn') } } end
for i = 1, O.args('n') do waited[i] = O.args('t') end
local starving_ms = O.args('n')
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
