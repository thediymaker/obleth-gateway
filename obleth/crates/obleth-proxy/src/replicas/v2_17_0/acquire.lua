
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

local totals, held = KEYS[1], KEYS[2]
local pool = ARGV[2]
local pf = 'p|' .. pool
local tf = 't|' .. pool .. '|' .. ARGV[3]
local kf = 'k|' .. pool .. '|' .. ARGV[4]
local now = now_ms()

local live = tonumber(redis.call('ZSCORE', KEYS[3], ARGV[1]))
if live == nil or live <= now then
  local c = redis.call('HMGET', totals, 'g', pf)
  return { -4, tonumber(c[2]) or 0, tonumber(c[1]) or 0 }
end

purge_holds(totals, KEYS[4], ARGV[10], ARGV[11], now)
if ARGV[14] == '1' then
  redis.call('HSET', totals, 'wa|' .. pool, now + tonumber(ARGV[9]))
  free_pool_holds(totals, KEYS[4], ARGV[10], ARGV[11], now, pool, ARGV[12])
end
local c = redis.call('HMGET', totals, 'g', pf, tf, kf, 'n|' .. pool)
local g, p = tonumber(c[1]) or 0, tonumber(c[2]) or 0
local tn, kn = tonumber(c[3]) or 0, tonumber(c[4]) or 0
local pn = tonumber(c[5]) or p

if ARGV[12] ~= '' then
  local hold = ARGV[10] .. ARGV[12]
  local h = redis.call('HGETALL', hold)
  if #h > 0 then
    for i = 1, #h, 2 do
      local n = tonumber(h[i + 1]) or 0
      if string.sub(h[i], 1, 2) == 'h|' then
        adjust(totals, h[i], -n)
        redis.call('ZREM', pool_holds(KEYS[4], string.sub(h[i], 3)), ARGV[12])
      else
        redis.call('HINCRBY', held, h[i], n)
      end
    end
    redis.call('DEL', hold)
    redis.call('ZREM', KEYS[4], ARGV[12])
    return { 2, p, g }
  end
  if ARGV[13] == '1' then
    return { 3, p, g }
  end
end

local tcap, kcap = tonumber(ARGV[7]), tonumber(ARGV[8])
local background = ARGV[16] == '1'
local slots = math.max(1, tonumber(ARGV[17] or '1') or 1)
-- The model's other pool: the slots it holds, the requests it runs, and,
-- for a background pool, whether it waits and for how many slots.
local sib, sibn, sibw, sibws = 0, 0, 0, 1
if ARGV[15] ~= '' then
  local s = redis.call('HMGET', totals, 'p|' .. ARGV[15], 'n|' .. ARGV[15],
    'w|' .. ARGV[15], 'ws|' .. ARGV[15])
  sib = tonumber(s[1]) or 0
  sibn = tonumber(s[2]) or sib
  sibw = tonumber(s[3]) or 0
  sibws = tonumber(s[4]) or 1
end
local code = 1
local yield = false
local floor = tonumber(ARGV[18] or '0') or 0
local under_floor = background and p + slots <= floor
  and pn + sibn + 1 <= (tonumber(ARGV[19] or '0') or 0)
if background and not under_floor then
  local w = redis.call('HMGET', totals, 'w|' .. ARGV[15], 'w')
  yield = (tonumber(w[1]) or 0) > now or (tonumber(w[2]) or 0) > now
end
local reserved = sibn
if not background and sibw > now and sib + sibws <= floor then
  reserved = sibn + 1
end
local pcap = tonumber(ARGV[5])
local fits = under_floor or p + reserved + slots <= pcap or (p == 0 and reserved < pcap)
if yield or not fits then code = 0
elseif g >= tonumber(ARGV[6]) then code = -1
elseif tcap > 0 and tn >= tcap then code = -2
elseif kcap > 0 and kn >= kcap then code = -3
end
if code ~= 1 then
  local mark = 'w|' .. pool
  if code == -1 and not background then mark = 'w' end
  redis.call('HSET', totals, mark, now + tonumber(ARGV[9]))
  if background then redis.call('HSET', totals, 'ws|' .. pool, slots) end
  return { code, p, g }
end

local counted = { 'g', tf, kf }
if background then counted[4] = 'n|' .. pool end
for _, f in ipairs(counted) do
  redis.call('HINCRBY', totals, f, 1)
  redis.call('HINCRBY', held, f, 1)
end
redis.call('HINCRBY', totals, pf, slots)
redis.call('HINCRBY', held, pf, slots)
return { 1, p + slots, g + 1 }
