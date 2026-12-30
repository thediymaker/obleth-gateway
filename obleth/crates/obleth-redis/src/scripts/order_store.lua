-- What every order script reads and writes with. Nothing is written until
-- flush(): until then changes are kept here, and reads see them. So a script
-- that fails on the way leaves no trace.
--
-- KEYS: replicas, ordering, totals, holds, recent, chain, lines
-- ARGV: 1 prefix of the order's own keys, 2 prefix of holdings, 3 prefix of
-- held slots, 4 key of a clock that only tests set ('' for Redis' own),
-- 5 the algorithm, 'h' or 'w', 6 the gateway, 7 its epoch, 8 the channel that
-- wakes who waits for a slot without the order, 9.. what the script takes
--
-- Functions, and what a call keeps, are fields of one table: Lua finds each
-- outer variable of each function by walking the list of all of them, at
-- every call of a script, which took longer than most scripts do now.
local started, call = os.clock(), redis.call
local floor, ceil, max, min = math.floor, math.ceil, math.max, math.min
local byte, char, sub, format = string.byte, string.char, string.sub, string.format
local pack, unpack_all = cmsgpack.pack, cmsgpack.unpack
local struct_pack, struct_unpack = struct.pack, struct.unpack
local O = {
  REPLICAS = KEYS[1], ORDERING = KEYS[2], TOTALS = KEYS[3], HOLDS = KEYS[4], RECENT = KEYS[5],
  CHAIN = KEYS[6], LINES = KEYS[7],
  ORDER = ARGV[1], HELD = ARGV[2], HOLD = ARGV[3], BY_GROUP = ARGV[5] == 'h', epoch = tonumber(ARGV[7]),
  -- The argument read last.
  arg_at = 8,
  -- Counts by key and field, as far as known, and which of them have changed.
  counts = {}, recounted = {},
  -- Pools by name, false for none.
  pools = {},
  -- The call on its way: who calls (false for nobody), what is one for all
  -- gateways, their lines, what the call gives, the pools something was freed
  -- in and those the reply tells of, how much it may do still, and whether
  -- something is left to do.
  caller = false, shared = false, lines = {}, grants = {}, touched = {}, told = {},
  grants_left = 8, drops_left = 16, more = false,
  -- What became of offers and lines, for the metrics (`OrderTally`): offers
  -- taken, lapsed and refunded, and lines voided.
  taken = 0, lapsed = 0, refunded = 0, voided = 0,
  -- How many gateways are live and how many of them take part.
  live = 0, ordering = 0,
  -- Whether gateways that claim have changed counts (see `count_again`).
  outside = false,
  -- Prices by pool, and the pools whose price has changed.
  prices = {}, priced = false,
  -- What few calls need is false until its section makes a table of it: a
  -- table takes as long as a function.
  indexes = false, holds = false, waits = false, offers = false, dropped = false, commands = false,
  live_until = false, offers_changed = false, pokes = false,
  -- Whether a pool was kept from a slot since it is for a claim.
  held_back = false,
  -- Requests that ran in all pools before the call, while that may matter.
  running = 0,
}

-- Redis runs all of a script at every call, and a function costs about as much
-- time by being there as by being called. So those that not every call needs
-- are in sections, each defined when the first of them is used: `indexing`,
-- the `rules` of an order somebody waits in, `serving` those, `placing` a
-- request in a slot or in line, `holding` slots for sessions, a request
-- `ending`, one `arriving`, both `calmly` where nobody waits, `reading` what is
-- said of them, and what is `seldom` needed. A script that knows it needs one
-- says so, or those before it are defined as well. A field of `O`
-- that is read must not be nil: Lua looks for it in all sections then.
local sections = {}
function O.section(name, define)
  local before = sections[name]
  sections[name] = before and function()
    before()
    define()
  end or define
end
function O.define(name)
  local section = sections[name]
  if section then
    sections[name] = nil
    section()
  end
end
O.SECTIONS = { 'indexing', 'rules', 'serving', 'placing', 'holding', 'ending', 'arriving', 'calmly', 'reading',
  'seldom' }
setmetatable(O, { __index = function(_, field)
  for _, name in ipairs(O.SECTIONS) do
    O.define(name)
    local found = rawget(O, field)
    if found ~= nil then return found end
  end
end })

-- The next arguments, one for each letter of `kinds`: `n` a number, `t` text.
function O.args(kinds)
  local at, out, kind = O.arg_at, {}, { byte(kinds, 1, -1) }
  for i = 1, #kind do
    local x = ARGV[at + i] or O.refuse('an argument is missing')
    if kind[i] == 110 then
      x = tonumber(x)
      -- Neither NaN nor infinite.
      if not x or x - x ~= 0 then O.refuse('argument ' .. at + i .. ' is not a number') end
    end
    out[i] = x
  end
  O.arg_at = at + #kind
  return unpack(out)
end

local now
if ARGV[4] == '' then
  local t = call('TIME')
  now = t[1] * 1000 + floor(t[2] / 1000)
  O.now_us = t[1] * 1000000 + t[2]
else
  now = tonumber(call('GET', ARGV[4]))
  O.now_us = now * 1000
end

-- ---- counts: hashes of whole numbers, gone at 0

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
  local c = O.counts[key]
  if c then
    local missing = {}
    for i = 1, #fields do
      if not c[fields[i]] then missing[#missing + 1] = fields[i] end
    end
    fields = missing
  else
    c = {}
    O.counts[key] = c
  end
  for i = 1, #fields, 1000 do
    local last = min(i + 999, #fields)
    local found = call('HMGET', key, unpack(fields, i, last))
    for j = i, last do c[fields[j]] = tonumber(found[j - i + 1] or 0) end
  end
end
-- `by` more of it, or less, but never below 0.
function O.change(key, field, by)
  local c = O.counts[key]
  local n = c and c[field] or O.count(key, field)
  local after = max(0, n + by)
  if after == n then return end
  O.counts[key][field] = after
  local r = O.recounted[key]
  if not r then
    r = {}
    O.recounted[key] = r
  end
  r[field] = true
end

-- ---- numbers and text as bytes that sort like them

function O.enc(x)
  -- The sign bit goes up for what is not negative; + 0 makes a plain zero of
  -- the negative one.
  if x >= 0 then return struct_pack('>d', -(x + 0)) end
  local b = { byte(struct_pack('>d', x), 1, 8) }
  for i = 1, 8 do b[i] = 255 - b[i] end
  return char(unpack(b))
end
-- Call `command` on `key` with `args`, in pieces that Lua can pass on.
function O.in_pieces(command, key, args)
  for i = 1, #args, 1000 do
    call(command, key, unpack(args, i, min(i + 999, #args)))
  end
end

-- ---- indexes: sorted sets read by the first bytes of their members. A part
-- is what starts with one prefix.

O.section('indexing', function()
  -- Parts by key and prefix.
  O.indexes = {}
  -- Standing and turn.
  function O.enc_standing(v, seq)
    if v >= 0 then return struct_pack('>dd', -(v + 0), -seq) end
    return O.enc(v) .. O.enc(seq)
  end
  local NONE = {}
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

  function O.part(key, prefix)
    local parts = O.indexes[key]
    if not parts then
      parts = {}
      O.indexes[key] = parts
    end
    local p = parts[prefix]
    if not p then
      -- `add` and `del`: what is put in and taken out, NONE until something is.
      -- `found`: what Redis has, as far as it was read (`all`: to the end). All
      -- before `from` is taken out. `low`: the first of it that is not, and
      -- `least` the lowest put in; false for none, nil for not known.
      p = { key = key, prefix = prefix, add = NONE, del = NONE, least = false,
        found = NONE, from = 1, all = false }
      parts[prefix] = p
    end
    return p
  end
  function O.put_in(p, m)
    if p.del[m] then
      p.del[m] = nil
      p.low, p.from = nil, 1
      return
    end
    if p.add == NONE then p.add = {} end
    p.add[m] = true
    if p.least == false or (p.least and O.before(m, p.least, #p.prefix + 1)) then p.least = m end
  end
  function O.take_out(p, m)
    if p.add[m] then
      p.add[m] = nil
      if p.least == m then p.least = nil end
      return
    end
    if p.del == NONE then p.del = {} end
    p.del[m] = true
    if p.low == m then p.low = nil end
  end
end)

O.section('rules', function()
  function O.set_count(key, field, n) O.change(key, field, n - O.count(key, field)) end
end)

O.section('serving', function()
  function O.dec(s, i)
    if byte(s, i) >= 128 then return -struct_unpack('>d', s, i) end
    local bytes = { byte(s, i, i + 7) }
    for j = 1, 8 do bytes[j] = 255 - bytes[j] end
    return (struct_unpack('>d', char(unpack(bytes))))
  end
  -- Go on reading, up to `upto`, at most `n` more (-1: all). How many came.
  function O.read_on(p, upto, n)
    local found = p.found
    local last = found[#found]
    local more = call('ZRANGEBYLEX', p.key, last and '(' .. last or '[' .. p.prefix, '(' .. upto,
      'LIMIT', 0, n)
    if not last then
      p.found = more
    else
      for i = 1, #more do found[#found + 1] = more[i] end
    end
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
    local out, i = {}, #p.prefix + 1
    if upto then
      local m = O.first(p)
      if not m or not O.before(m, upto, i) then return out end
    end
    local last = p.found[#p.found]
    if not p.all and not (upto and last and not O.before(last, upto, i)) then
      O.read_on(p, upto or p.prefix .. '\255', -1)
      p.all = not upto
    end
    local found = p.found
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
end)

O.section('seldom', function()
  -- An error of the caller's, as Redis' own are: a table (see `guarded`).
  function O.refuse(why) error({ err = 'ERR ' .. why }) end
  function O.by_bytes(a, b) return O.before(a, b, 1) end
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
end)
