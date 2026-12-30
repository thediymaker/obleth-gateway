-- What the heartbeat and the farewell of a gateway have in common.
local CHANNEL, POOLS_PER_BEAT, QUIET_PER_BEAT = ARGV[8], 32, 512
-- Housekeeping: `PoolOrder::forget_quiet_tenants`.
local function forget_quiet_tenants(p)
  O.scan(p)
  if p.quiet_n > 0 then
    local quiet = O.quiet_of(p)
    local levels, last = {}, {}
    for i = 1, #quiet do
      local t = quiet[i]
      local g = O.group(p, t.group)
      local scope = g.scope
      levels[scope] = levels[scope] or O.level_t(p, g)
      if t.v <= levels[scope] then O.drop_t(p, t) else last[scope] = t end
    end
    for _, t in pairs(last) do
      if O.is_alone(p, O.group(p, t.group)) then O.drop_t(p, t) end
    end
  end
  O.forget_empty_groups(p)
end

-- The housekeeping of the pools whose turn it is, and a look whether somebody
-- waits there for nothing.
local function look_after_pools()
  local before, turns = {}, {}
  local names = call('SMEMBERS', O.ORDER .. 'pools')
  table.sort(names, O.by_bytes)
  for _, name in ipairs(names) do
    local list = O.by_bytes(O.shared.beat_at, name) and turns or before
    list[#list + 1] = name
  end
  for _, name in ipairs(before) do turns[#turns + 1] = name end
  local quiet = 0
  for i = 1, min(#turns, POOLS_PER_BEAT) do
    local p = O.pool_of(turns[i])
    quiet = quiet + p.quiet_n
    if quiet > QUIET_PER_BEAT then break end
    forget_quiet_tenants(p)
    O.touch(turns[i])
    O.shared.beat_at = turns[i]
  end
end

-- Until when `gateway` is live: 0 for gone.
function O.beat(gateway, till)
  local found = call('HMGET', O.LINES, '#', '!')
  O.take_shared(found[1], found[2])
  O.live_until = { [gateway] = till }
  -- A line whose gateway is in the set of the live no more, and was not
  -- taken off by an order's heartbeat: gateways without one have been here.
  for _, field in ipairs(call('HKEYS', O.LINES)) do
    if sub(field, 1, 1) == '@' and field ~= '@' .. gateway and not call('ZSCORE', O.REPLICAS, sub(field, 2)) then
      O.shared.mixed = true
    end
  end
  O.count_live()
  local ordered = O.all_take_part()
  local gone = {}
  if till <= now then gone[1] = gateway end
  for _, name in ipairs(call('ZRANGEBYSCORE', O.REPLICAS, '-inf', now)) do
    if name ~= gateway then gone[#gone + 1] = name end
  end

  if ordered then
    O.note_running()
    O.expire()
    for _, name in ipairs(gone) do
      if O.line_of(name) then
        O.void(name, false)
        O.lines[name] = false
        O.later('HDEL', O.LINES, '@' .. name)
      end
      O.replace_holdings(name, {}, {})
    end
    O.drop_past_aside()
    look_after_pools()
    O.finish()
    local rates = call('HGETALL', O.ORDER .. 'prices')
    for i = 1, #rates, 2 do
      local _, _, _, _, at = unpack_all(rates[i + 1])
      if not O.pool_of(rates[i]) and at + 600000 <= now then O.later('HDEL', O.ORDER .. 'prices', rates[i]) end
    end
  else
    -- As `REPLICA_HEARTBEAT`: free what nobody holds any more, and wake who
    -- waits for a slot on its own gateway.
    local freed = {}
    local function free_all(owner, hold)
      for field in pairs(O.reclaim(owner)) do
        local kind = sub(field, 1, 2)
        if kind == 'p|' then O.push_new(freed, sub(field, 3)) end
        if kind == 'h|' then O.unlist_hold(sub(field, 3), hold) end
      end
    end
    for _, name in ipairs(gone) do free_all(O.HELD .. name) end
    for _, id in ipairs(call('ZRANGEBYSCORE', O.HOLDS, '-inf', now)) do
      O.hold_until(id, false)
      free_all(O.HOLD .. id, id)
    end
    for _, pool in ipairs(freed) do
      local here, all = O.count(O.TOTALS, 'w|' .. pool), O.count(O.TOTALS, 'w')
      if here > now or all > now then O.later('PUBLISH', CHANNEL, pool) end
      if here <= now then
        O.set_count(O.TOTALS, 'w|' .. pool, 0)
        O.set_count(O.TOTALS, 'ws|' .. pool, 0)
      end
      if all <= now then O.set_count(O.TOTALS, 'w', 0) end
    end
  end

  if till > now then
    O.later('ZADD', O.REPLICAS, till, gateway)
    O.later('ZADD', O.ORDERING, till, ARGV[5] .. '|' .. gateway)
    O.later('ZREM', O.ORDERING, (O.BY_GROUP and 'w' or 'h') .. '|' .. gateway)
  end
  for _, name in ipairs(gone) do
    O.later('ZREM', O.REPLICAS, name)
    O.later('ZREM', O.ORDERING, 'w|' .. name, 'h|' .. name)
  end
  O.later('ZREMRANGEBYSCORE', O.ORDERING, '-inf', now)
  O.flush()
  O.count_live()
  return ordered
end
