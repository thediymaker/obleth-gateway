local r = O.read_ended()
local refused = O.begin()
if refused then return { refused } end
local calm = not O.touched[1]
local pool, id, key, slots, own, at = r.pool, r.id, r.key, r.slots, r.own, r.at
O.touch(pool)
local mine = O.HELD .. O.caller
O.prefetch(O.TOTALS, O.with_sibling(pool, { unpack(own) }))
O.prefetch(mine, own)
local p = O.pool_of(pool, { 'g' .. at.group, 't' .. id, 'k' .. key })
local bill = O.price(r)

-- The short way of a request that ends where nobody waits: `settle_bill` and
-- `recount_one`, where every level is the clock, nobody is held and no key is
-- in line. False, with nothing changed, if there is more to it than that.
local function end_at_once()
  local totals, g, t, k = O.TOTALS, O.group(p, at.group), O.tenant(p, id), O.key_of(p, key)
  if r.hold ~= '' or r.how == 'u' or at.ledger ~= p.ledger or at.tenant ~= id or at.key ~= key
    or not (g and t and k) or g.seq ~= at.seq_g or t.seq ~= at.seq_t or k.seq ~= at.seq_k
    or t.group ~= at.group or t.quiet or k.tenant ~= id or k.seat then
    return false
  end
  for i = 1, #own do
    local n = i == 2 and slots or 1
    if O.count(mine, own[i]) < n or O.count(totals, own[i]) < n then return false end
  end
  local delta = bill and bill - at.cost
  local v_g, v_t, v_k = g.v, t.v, k.v
  if bill then v_g, v_t, v_k = v_g + delta / at.w_g, v_t + delta / at.w_t, v_k + delta / at.w_k end
  local t_runs, k_runs = O.count(totals, own[3]) - 1, O.count(totals, own[4]) - 1
  local is_idle, is_quiet, clock_t = k_runs == 0 and v_k > t.clock, false, O.BY_GROUP and g.clock or p.clock
  -- With nothing waiting or running nobody is ahead of anyone.
  local is_last = O.count(totals, own[2]) == slots
  if is_idle and t.idle >= MAX_IDLE_KEYS and not is_last then return false end
  if t_runs == 0 and not is_last then
    is_quiet = v_t > clock_t and (O.BY_GROUP and g or p)[O.BY_GROUP and 'tenants' or 'tenants_n'] > 1
    if k_runs > 0 or t.idle ~= t.keys - 1 or is_quiet and p.quiet_n >= MAX_QUIET
      or not is_quiet and t.idle > 0 then
      return false
    end
  end

  for i = 1, #own do
    local n = i == 2 and slots or 1
    O.change(mine, own[i], -n)
    O.change(totals, own[i], -n)
  end
  O.told[1] = pool
  if is_last then
    O.pools[pool], O.dropped = false, { [pool] = true }
    O.change(totals, 'wa|' .. pool, -O.count(totals, 'wa|' .. pool))
    return true
  end
  g.running = g.running + t_runs - t.running
  g.v, t.v, k.v, t.running, k.running = v_g, v_t, v_k, t_runs, k_runs
  p.saved = { g, t, k }
  if t_runs == 0 and not is_quiet then
    t.gone, k.gone, p.tenants[id], p.keys[key] = true, true, false, false
    p.tenants_n, g.tenants = p.tenants_n - 1, g.tenants - 1
    O.place(p, g, t, false, g.scope, id)
    if g.tenants == 0 and g.v <= p.clock_g then
      O.place_g(p, g, false)
      g.gone, p.groups[at.group] = true, false
      return true
    end
  else
    if is_idle then
      k.seat, t.idle = 'i', t.idle + 1
      O.move(p, k, 'i' .. id .. O.enc(v_k) .. key, 37)
    elseif k_runs == 0 then
      k.gone, p.keys[key], t.keys = true, false, t.keys - 1
    end
    if is_quiet then t.quiet, p.quiet_n = true, p.quiet_n + 1 end
    if is_quiet then O.place(p, g, t, 'q', g.scope, id) end
  end
  if g.running == 0 or g.tenants == 0 then O.place_g(p, g, g.running > 0 and 'a' or g.tenants == 0 and 'e') end
  return true
end
if calm and p and O.is_calm(pool, p) and end_at_once() then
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
