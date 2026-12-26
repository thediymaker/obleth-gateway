-- What every order script reads and writes with. Nothing is written until
-- flush(): until then changes are kept here, and reads see them. So a script
-- that fails on the way leaves no trace.
--
-- KEYS: replicas, ordering, totals, holds, recent, chain, lines
-- ARGV: 1 prefix of the order's own keys, 2 prefix of holdings, 3 prefix of
-- held slots, 4 key of a clock that only tests set ('' for Redis' own),
-- 5 the algorithm, 'h' or 'w', 6 the gateway, 7 its epoch, 8.. what the
-- script takes
--
-- Functions, and what a call keeps, are fields of one table: Lua finds each
-- outer variable of each function by walking the list of all of them, at
-- every call of a script, which took longer than most scripts do now.
local O = {}
local call = redis.call
local floor, ceil, max, min = math.floor, math.ceil, math.max, math.min
local byte, char, sub = string.byte, string.char, string.sub
local pack, unpack_all = cmsgpack.pack, cmsgpack.unpack
local struct_pack = struct.pack
O.REPLICAS, O.ORDERING, O.TOTALS, O.HOLDS = KEYS[1], KEYS[2], KEYS[3], KEYS[4]
O.RECENT, O.CHAIN, O.LINES = KEYS[5], KEYS[6], KEYS[7]
O.ORDER, O.HELD, O.HOLD = ARGV[1], ARGV[2], ARGV[3]
O.BY_GROUP = ARGV[5] == 'h'

-- An error of the caller's, as Redis' own are: a table (see `guarded`).
function O.refuse(why) error({ err = 'ERR ' .. why }) end
O.arg_at = 7
function O.text()
  O.arg_at = O.arg_at + 1
  return ARGV[O.arg_at] or O.refuse('an argument is missing')
end
function O.number()
  local n = tonumber(O.text())
  if not n or n ~= n or n == math.huge or n == -math.huge then
    O.refuse('argument ' .. O.arg_at .. ' is not a number')
  end
  return n
end

local now
if ARGV[4] == '' then
  local t = call('TIME')
  now = tonumber(t[1]) * 1000 + floor(tonumber(t[2]) / 1000)
  O.now_us = tonumber(t[1]) * 1000000 + tonumber(t[2])
else
  now = tonumber(call('GET', ARGV[4]))
  O.now_us = now * 1000
end

-- Commands for flush(), for what is not read again.
O.commands = {}
function O.later(...)
  O.commands[#O.commands + 1] = { ... }
end

-- ---- counts: hashes of whole numbers, gone at 0

O.counts, O.recounted = {}, {}
function O.count(key, field)
  local c = O.counts[key]
  if not c then
    c = {}
    O.counts[key] = c
  end
  local n = c[field]
  if not n then
    n = tonumber(call('HGET', key, field)) or 0
    c[field] = n
  end
  return n
end
-- Read together what is about to be counted one by one.
function O.prefetch(key, fields)
  local c = O.counts[key] or {}
  O.counts[key] = c
  local missing = {}
  for i = 1, #fields do
    if not c[fields[i]] then missing[#missing + 1] = fields[i] end
  end
  for i = 1, #missing, 1000 do
    local last = min(i + 999, #missing)
    local found = call('HMGET', key, unpack(missing, i, last))
    for j = i, last do c[missing[j]] = tonumber(found[j - i + 1]) or 0 end
  end
end
function O.set_count(key, field, n)
  if O.count(key, field) == n then return end
  O.counts[key][field] = n
  local r = O.recounted[key]
  if not r then
    r = {}
    O.recounted[key] = r
  end
  r[field] = true
end
function O.change(key, field, n) O.set_count(key, field, max(0, O.count(key, field) + n)) end
-- Every count of `key` above 0.
function O.counts_of(key)
  local all = call('HGETALL', key)
  local c = O.counts[key] or {}
  O.counts[key] = c
  for i = 1, #all, 2 do
    if not c[all[i]] then c[all[i]] = tonumber(all[i + 1]) or 0 end
  end
  local out = {}
  for field, n in pairs(c) do
    if n > 0 then out[field] = n end
  end
  return out
end

-- ---- numbers and text as bytes that sort like them

function O.enc(x)
  if x >= 0 then
    -- + 0 makes a plain zero of the negative one.
    local s = struct_pack('>d', x + 0)
    return char(byte(s) + 128) .. sub(s, 2)
  end
  local b = { byte(struct_pack('>d', x), 1, 8) }
  for i = 1, 8 do b[i] = 255 - b[i] end
  return char(unpack(b))
end
function O.dec(s, i)
  local b = byte(s, i)
  if b >= 128 then
    return (struct.unpack('>d', char(b - 128) .. sub(s, i + 1, i + 7)))
  end
  local bytes = { byte(s, i, i + 7) }
  for j = 1, 8 do bytes[j] = 255 - bytes[j] end
  return (struct.unpack('>d', char(unpack(bytes))))
end
-- Bytewise from `i` on, as Redis sorts. `<` on text would go by the
-- server's locale.
function O.before(a, b, i)
  while true do
    local x, y = byte(a, i), byte(b, i)
    if x ~= y then return (x or -1) < (y or -1) end
    if not x then return false end
    i = i + 1
  end
end
function O.by_bytes(a, b) return O.before(a, b, 1) end

-- ---- indexes: sorted sets read by the first bytes of their members. A part
-- is what starts with one prefix.

O.indexes = {}
function O.part(key, prefix)
  local parts = O.indexes[key]
  if not parts then
    parts = {}
    O.indexes[key] = parts
  end
  local p = parts[prefix]
  if not p then
    -- `found`: what Redis has, as far as it was read (`all`: to the end). All
    -- before `from` is taken out. `low`: the first of it that is not, and
    -- `least` the lowest put in; false for none, nil for not known.
    p = { key = key, prefix = prefix, add = {}, del = {}, least = false,
      found = {}, from = 1, all = false }
    parts[prefix] = p
  end
  return p
end
function O.put_in(p, m)
  if p.del[m] then
    p.del[m] = nil
    p.low, p.from = nil, 1
  else
    p.add[m] = true
    if p.least == false or (p.least and O.before(m, p.least, #p.prefix + 1)) then p.least = m end
  end
end
function O.take_out(p, m)
  if p.add[m] then
    p.add[m] = nil
    if p.least == m then p.least = nil end
  else
    p.del[m] = true
    if p.low == m then p.low = nil end
  end
end
-- Go on reading, up to `upto`, at most `n` more (-1: all). How many came.
function O.read_on(p, upto, n)
  local found = p.found
  local last = found[#found]
  local more = call('ZRANGEBYLEX', p.key, last and '(' .. last or '[' .. p.prefix, '(' .. upto,
    'LIMIT', 0, n)
  for i = 1, #more do found[#found + 1] = more[i] end
  return #more
end
-- The first member, or false.
function O.first(p)
  if p.low == nil then
    p.low = false
    while true do
      local m = p.found[p.from]
      if m then
        if not p.del[m] then
          p.low = m
          break
        end
        p.from = p.from + 1
      elseif p.all then
        break
      else
        -- One is taken out and the next one asked for, most of the time.
        local n = #p.found == 0 and 2 or 16
        p.all = O.read_on(p, p.prefix .. '\255', n) < n
      end
    end
  end
  if p.least == nil then
    p.least = false
    for m in pairs(p.add) do
      if not p.least or O.before(m, p.least, #p.prefix + 1) then p.least = m end
    end
  end
  if p.low and p.least then
    return O.before(p.least, p.low, #p.prefix + 1) and p.least or p.low
  end
  return p.low or p.least
end
-- All members, or those before `upto`, in no order.
function O.members(p, upto)
  local out, found, i = {}, p.found, #p.prefix + 1
  if upto then
    local m = O.first(p)
    if not m or not O.before(m, upto, i) then return out end
  end
  local last = found[#found]
  if not p.all and not (upto and last and not O.before(last, upto, i)) then
    O.read_on(p, upto or p.prefix .. '\255', -1)
    p.all = not upto
  end
  for j = p.from, #found do
    local m = found[j]
    if upto and not O.before(m, upto, i) then break end
    if not p.del[m] then out[#out + 1] = m end
  end
  for m in pairs(p.add) do
    if not upto or O.before(m, upto, i) then out[#out + 1] = m end
  end
  return out
end

-- Call `command` on `key` with `args`, in pieces that Lua can pass on.
function O.in_pieces(command, key, args)
  for i = 1, #args, 1000 do
    call(command, key, unpack(args, i, min(i + 999, #args)))
  end
end
