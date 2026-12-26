
if redis.replicate_commands then redis.replicate_commands() end
local function now_ms()
  local t = redis.call('TIME')
  return tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
end
local function adjust(key, field, n)
  local v = redis.call('HINCRBY', key, field, n)
  if v <= 0 then redis.call('HDEL', key, field) end
  return v
end
local function wake(totals, pool, channel, now)
  local w = redis.call('HMGET', totals, 'w|' .. pool, 'w')
  local wp, wg = tonumber(w[1]) or 0, tonumber(w[2]) or 0
  if wp > now or wg > now then
    redis.call('PUBLISH', channel, pool)
  end
  if wp ~= 0 and wp <= now then redis.call('HDEL', totals, 'w|' .. pool, 'ws|' .. pool) end
  if wg ~= 0 and wg <= now then redis.call('HDEL', totals, 'w') end
end
local function reclaim(totals, held, channel, now)
  local h = redis.call('HGETALL', held)
  for i = 1, #h, 2 do
    local n = tonumber(h[i + 1]) or 0
    if n > 0 then
      adjust(totals, h[i], -n)
      if string.sub(h[i], 1, 2) == 'p|' then
        wake(totals, string.sub(h[i], 3), channel, now)
      end
    end
  end
  redis.call('DEL', held)
end
local function pool_holds(holds, pool)
  return holds .. ':' .. pool
end
local function free_hold(totals, holds, prefix, channel, now, id)
  local hold = prefix .. id
  for _, f in ipairs(redis.call('HKEYS', hold)) do
    if string.sub(f, 1, 2) == 'h|' then
      redis.call('ZREM', pool_holds(holds, string.sub(f, 3)), id)
    end
  end
  reclaim(totals, hold, channel, now)
  redis.call('ZREM', holds, id)
end
local function purge_holds(totals, holds, prefix, channel, now)
  for _, id in ipairs(redis.call('ZRANGEBYSCORE', holds, '-inf', now)) do
    free_hold(totals, holds, prefix, channel, now, id)
  end
end
local function free_pool_holds(totals, holds, prefix, channel, now, pool, keep)
  for _, id in ipairs(redis.call('ZRANGE', pool_holds(holds, pool), 0, -1)) do
    if id ~= keep then
      free_hold(totals, holds, prefix, channel, now, id)
    end
  end
end

local totals, held, holds, recent, chain = KEYS[1], KEYS[2], KEYS[3], KEYS[4], KEYS[5]
local pool = ARGV[1]
local pf = 'p|' .. pool
local hf = 'h|' .. pool
local now = now_ms()
purge_holds(totals, holds, ARGV[5], ARGV[4], now)
local cutoff = now - tonumber(ARGV[10])
for _, id in ipairs(redis.call('ZRANGEBYSCORE', recent, '-inf', cutoff)) do
  redis.call('HDEL', chain, id)
end
redis.call('ZREMRANGEBYSCORE', recent, '-inf', cutoff)
local prev = tonumber(redis.call('ZSCORE', recent, ARGV[6]))
redis.call('ZADD', recent, now, ARGV[6])
local chained = prev ~= nil and (now - tonumber(ARGV[9])) - prev <= tonumber(ARGV[7])
local w = redis.call('HMGET', totals, 'w|' .. pool, 'w', 'wa|' .. pool)
local waited = (tonumber(w[1]) or 0) > now or (tonumber(w[2]) or 0) > now
local starving = (tonumber(w[3]) or 0) > now
if w[3] and not starving then redis.call('HDEL', totals, 'wa|' .. pool) end
local run = tonumber(redis.call('HGET', chain, ARGV[6])) or 0
local fields = { 'g', pf, 't|' .. pool .. '|' .. ARGV[2], 'k|' .. pool .. '|' .. ARGV[3], 'n|' .. pool }
local hold = ARGV[5] .. ARGV[6]

if chained
  and not starving
  and (not waited or run < tonumber(ARGV[11]))
  and (tonumber(redis.call('HGET', held, pf)) or 0) > 0
  and (tonumber(redis.call('HGET', totals, hf)) or 0) < tonumber(ARGV[8])
  and redis.call('EXISTS', hold) == 0 then
  for _, f in ipairs(fields) do
    if (tonumber(redis.call('HGET', held, f)) or 0) > 0 then
      adjust(held, f, -1)
      redis.call('HINCRBY', hold, f, 1)
    end
  end
  redis.call('HINCRBY', hold, hf, 1)
  redis.call('HINCRBY', totals, hf, 1)
  redis.call('ZADD', holds, now + tonumber(ARGV[7]), ARGV[6])
  redis.call('ZADD', pool_holds(holds, pool), now + tonumber(ARGV[7]), ARGV[6])
  if waited then
    redis.call('HSET', chain, ARGV[6], run + 1)
  else
    redis.call('HDEL', chain, ARGV[6])
  end
  local c = redis.call('HMGET', totals, pf, 'g')
  return { 2, tonumber(c[1]) or 0, tonumber(c[2]) or 0 }
end

redis.call('HDEL', chain, ARGV[6])
local freed = 0
for _, f in ipairs(fields) do
  if (tonumber(redis.call('HGET', held, f)) or 0) > 0 then
    adjust(held, f, -1)
    adjust(totals, f, -1)
    if f == pf then freed = 1 end
  end
end
if freed == 1 then wake(totals, pool, ARGV[4], now) end
local c = redis.call('HMGET', totals, pf, 'g')
return { freed, tonumber(c[1]) or 0, tonumber(c[2]) or 0 }
