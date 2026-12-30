-- For tests: everything the order's scripts left in Redis, as the lines of
-- `ClusterOrder::dump`, and what does not fit together as lines that begin
-- with `BAD`.
local out = {}
local function say(...)
  local words = { ... }
  for i = 1, #words do
    if type(words[i]) == 'number' then words[i] = string.format('%.0f', words[i]) end
    words[i] = tostring(words[i])
  end
  out[#out + 1] = table.concat(words, ' ')
end
local function bits(x)
  return (string.gsub(struct.pack('>d', x + 0), '.', function(c) return string.format('%02x', byte(c)) end))
end
local function readable(m)
  return (string.gsub(m, '[^%w|:-]', function(c) return string.format('.%02x', byte(c)) end))
end
local function rest(name, prefix) return sub(name, #prefix + 1) end
local function under(prefix)
  local names = {}
  local pattern = string.gsub(prefix, '[%[%]%*%?\\]', '\\%0')
  for i, name in ipairs(call('KEYS', pattern .. '*')) do names[i] = rest(name, prefix) end
  return names
end
local function pairs_of(command, key, ...)
  local all, list = call(command, key, ...), {}
  for i = 1, #all, 2 do list[#list + 1] = { all[i], all[i + 1] } end
  return list
end

for _, r in ipairs(pairs_of('HGETALL', O.TOTALS)) do
  if sub(r[1], 1, 3) == 'wa|' then
    say('starving', sub(r[1], 4), r[2])
  elseif r[1] == 'w' then
    if tonumber(r[2]) > now then say('claims', 'wait=' .. r[2]) end
  elseif r[1] == 'wc' then
    say('claims', 'passed=' .. r[2])
  elseif string.match(r[1], '^ws?|') then
    -- Of claims alone.
  else
    say('total', r[1], r[2])
  end
end
for _, owner in ipairs(under(O.HELD)) do
  for _, r in ipairs(pairs_of('HGETALL', O.HELD .. owner)) do say('held', owner, r[1], r[2]) end
end
for _, id in ipairs(under(O.HOLD)) do
  for _, r in ipairs(pairs_of('HGETALL', O.HOLD .. id)) do say('held-by-hold', id, r[1], r[2]) end
end
for _, pool in ipairs(under(O.HOLDS .. ':')) do
  for _, r in ipairs(pairs_of('ZRANGE', O.HOLDS .. ':' .. pool, 0, -1, 'WITHSCORES')) do
    say('listed', pool, r[1], r[2])
  end
end
for _, r in ipairs(pairs_of('ZRANGE', O.REPLICAS, 0, -1, 'WITHSCORES')) do say('replica', r[1], r[2]) end
for _, r in ipairs(pairs_of('ZRANGEBYSCORE', O.ORDERING, now + 1, '+inf', 'WITHSCORES')) do
  say('ordering', sub(r[1], 3), sub(r[1], 1, 1) == 'h' and 'Hierarchical' or 'Weighted', r[2])
end
for _, r in ipairs(pairs_of('ZRANGE', O.HOLDS, 0, -1, 'WITHSCORES')) do say('hold', r[1], r[2]) end
for _, r in ipairs(pairs_of('HGETALL', O.ORDER .. 'tickets')) do say('ticket', r[1], r[2]) end
for _, r in ipairs(pairs_of('ZRANGE', O.RECENT, 0, -1, 'WITHSCORES')) do say('recent', r[1], r[2]) end
for _, r in ipairs(pairs_of('HGETALL', O.CHAIN)) do say('chain', r[1], r[2]) end
for _, r in ipairs(pairs_of('HGETALL', O.ORDER .. 'prices')) do
  local a, b, c, d, at = unpack_all(r[2])
  say('price', r[1], bits(a), bits(b), bits(c), bits(d), at)
end
O.shared = O.unpack_shared(call('HGET', O.LINES, '#'))
local outside = call('ZRANGE', O.ORDER .. 'outside', 0, -1)
for _, field in ipairs(outside) do say('outside', field) end
local noted = call('HGET', O.LINES, '!')
if (outside[1] ~= nil) ~= (noted == '1') then say('BAD: outside', #outside) end
if noted == '2' then O.shared.mixed = true end
local function listed(names)
  local quoted = {}
  for i = 1, #names do quoted[i] = '"' .. names[i] .. '"' end
  return '[' .. table.concat(quoted, ', ') .. ']'
end
local voided = ''
for _, line in ipairs(O.shared.voided) do voided = voided .. line[1] .. string.format('|%.0f,', line[2]) end
local behind = {}
local aside = ''
for _, a in ipairs(O.shared.aside) do aside = aside .. a[1] .. string.format(':%.0f,', a[2]) end
for i, b in ipairs(O.shared.behind) do behind[i] = b[1] .. string.format('<%.0f', b[2]) end
say('shared turns=' .. string.format('%.0f ledger=%.0f', O.shared.turns, O.shared.ledger) .. ' mixed='
  .. tostring(O.shared.mixed) .. ' due=' .. listed(O.shared.due) .. ' interactive=' .. listed(O.shared.ceiling[1])
  .. ' background=' .. listed(O.shared.ceiling[2]) .. ' behind=' .. listed(behind) .. ' beat='
  .. O.shared.beat_at .. ' voided=' .. voided .. ' aside=' .. aside)
for _, field in ipairs(call('HKEYS', O.LINES)) do
  if sub(field, 1, 1) == '@' then
    local l = O.line_of(sub(field, 2))
    say('line', sub(field, 2), string.format('epoch=%.0f line=%.0f seen=%.0f strikes=%.0f struck=%.0f until=%.0f',
      l.epoch, l.line, l.seen, l.strikes, l.struck, l.muted))
  end
end

local queued = {}
for _, line in ipairs(under(O.ORDER .. 'waits:')) do
  for _, s in ipairs(call('ZRANGE', O.ORDER .. 'waits:' .. line, 0, -1)) do
    local id, w = O.dec(s, 1), O.read_waiting(s)
    say('waits', line, id, w.pool, w.key, w.arrival, w.turn, bits(w.cost), w.slots, w.hold)
    local gateway, n = string.match(line, '^(.*)|(%d+)$')
    queued[w.pool] = queued[w.pool] or {}
    local list = queued[w.pool][w.key] or {}
    queued[w.pool][w.key] = list
    list[#list + 1] = 'l' .. w.key .. O.place_of(w) .. O.ticket_text(gateway, tonumber(n), id)
  end
end
for _, gateway in ipairs(under(O.ORDER .. 'offers:')) do
  for id, g in pairs(O.offers_of(gateway)) do
    local at = g.at
    say('offer', gateway, id, g.turn, g.pool, g.slots, at.ledger, at.group, at.seq_g, at.tenant,
      at.seq_t, at.key, at.seq_k, bits(at.w_g), bits(at.w_t), bits(at.w_k), bits(at.cost))
  end
end

local with_order = {}
for _, pool in ipairs(call('SMEMBERS', O.ORDER .. 'pools')) do with_order[pool] = true end
for _, kind in ipairs({ 'order:', 'index:' }) do
  for _, pool in ipairs(under(O.ORDER .. kind)) do
    if not with_order[pool] then say('BAD: left behind', kind, pool) end
  end
end

local function dump_pool(pool)
  local p = O.pool_of(pool)
  if not p then
    say('BAD: no record of', pool)
    return
  end
  say('pool', pool, string.format('ledger=%.0f seq=%.0f arrivals=%.0f seeded=%s clocks=%s,%s slot=%s '
    .. 'waiting=%.0f keys=%.0f limits=%.0f,%.0f,%.0f,%.0f,%.0f', p.ledger, p.seq, p.arrivals,
    tostring(p.seeded), bits(p.clock_g), bits(p.clock), bits(p.slot_weight), p.waiting,
    p.waiting_keys, p.cap, p.model_cap, p.floor, p.global_cap, p.global_share))
  local expected, sums = {}, {}
  local function sum(of, name, n) sums[of .. '.' .. name] = (sums[of .. '.' .. name] or 0) + n end
  local function check(of, name, n)
    local counted = sums[of .. '.' .. name] or 0
    if counted ~= n then say('BAD: count', pool, of, name, 'is', n, 'and not', counted) end
  end
  -- The counts by weight, and by weight and running, that parts are worked
  -- out from.
  local by_weight, by_step = {}, {}
  local function count_in(owner, r, active, open)
    if not O.BY_GROUP then return end
    by_weight[owner] = by_weight[owner] or {}
    by_step[owner] = by_step[owner] or {}
    local w = bits(r.w)
    if active then by_weight[owner][w] = (by_weight[owner][w] or 0) + 1 end
    w = w .. '/' .. bits(r.running)
    if open then by_step[owner][w] = (by_step[owner][w] or 0) + 1 end
  end
  local function check_tally(of, list, size, counted)
    counted = counted or {}
    for i = 1, #list, size do
      local w = bits(list[i]) .. (size == 3 and '/' .. bits(list[i + 1]) or '')
      if counted[w] ~= list[i + size - 1] then say('BAD: tally', pool, of, w, list[i + size - 1], counted[w]) end
      counted[w] = nil
    end
    for w, n in pairs(counted) do say('BAD: tally', pool, of, w, 'nothing and not', n) end
  end
  local fields = call('HKEYS', p.key)
  for i = 1, #fields, 1000 do
    local found = call('HMGET', p.key, unpack(fields, i, min(i + 999, #fields)))
    for j = 1, #found do p.raw[fields[i + j - 1]] = found[j] end
  end
  local function each(kind, of, run)
    for _, field in ipairs(fields) do
      if sub(field, 1, 1) == kind then run(of(p, sub(field, 2))) end
    end
  end
  each('k', O.key_of, function(k)
    local t = O.tenant(p, k.tenant)
    local list = queued[pool] and queued[pool][k.id] or {}
    table.sort(list, O.by_bytes)
    for _, m in ipairs(list) do expected[m] = true end
    if #list ~= k.waiting then say('BAD: waiting of', k.id, k.waiting, 'and not', #list) end
    sum('pool', 'waiting', #list)
    sum('pool', 'waiting_keys', #list > 0 and 1 or 0)
    sum(t.id, 'keys', 1)
    sum(t.id, 'waiting', #list)
    local seat = 'out'
    if k.seat == 'r' then
      seat = string.format('ready:%.0f,%.0f', O.dec(k.head, 1), O.dec(k.head, 9))
      if k.head ~= sub(list[1] or '', 38, 53) then say('BAD: head of', k.id) end
      sum(t.id, 'ready', 1)
    end
    if k.seat == 'h' then seat = 'held' end
    if k.seat == 'i' then
      seat = 'idle'
      sum(t.id, 'idle', 1)
    end
    if k.at then expected[k.at] = true end
    O.catch_up(k, t.clock)
    say('key', pool, k.id, k.seq, k.tenant, k.w, k.cap, bits(k.v), k.waiting, k.running, seat)
  end)
  each('t', O.tenant, function(t)
    local g = O.group(p, t.group)
    for _, name in ipairs({ 'keys', 'waiting', 'ready', 'idle' }) do check(t.id, name, t[name]) end
    local kind = t.kind
    local is_quiet = t.waiting == 0 and t.running == 0 and t.idle == t.keys
    local held = t.ready == 0 or (t.cap > 0 and t.running >= t.cap)
    local right = t.waiting > 0 and (held and 't' or 'T') or t.running > 0 and 'b' or t.quiet and 'q'
    if kind ~= right or (t.quiet and not is_quiet) then say('BAD: place of', t.id, kind, right) end
    sum('g' .. g.name, 'tenants', 1)
    sum('g' .. g.name, 'waiting', t.waiting)
    sum('g' .. g.name, 'running', t.running)
    sum('g' .. g.name, 'active', (kind == 'T' or kind == 't' or kind == 'b') and 1 or 0)
    sum('g' .. g.name, 'open', kind == 'T' and 1 or 0)
    sum('g' .. g.name, 'held_n', kind == 't' and 1 or 0)
    sum('pool', 'tenants_n', 1)
    sum('pool', 'quiet_n', t.quiet and 1 or 0)
    count_in(g, t, kind and kind ~= 'q', kind == 'T')
    if t.at then expected[t.at] = true end
    if O.BY_GROUP and kind == 'T' then
      expected['p' .. g.scope .. struct_pack('>dd', t.w, t.running) .. O.enc(t.at_v) .. O.enc(t.seq) .. t.id] = true
    end
    O.catch_up(t, O.BY_GROUP and g.clock or p.clock)
    say('tenant', pool, t.id, t.seq, t.group, t.w, t.cap, bits(t.v), bits(t.clock), t.waiting,
      t.running, t.keys, t.idle, t.quiet)
  end)
  each('g', O.group, function(g)
    for _, name in ipairs({ 'tenants', 'waiting', 'running', 'active', 'open', 'held_n' }) do
      check('g' .. g.name, name, g[name])
    end
    local right = g.waiting > 0 and (g.open > 0 and 'G' or 'g') or g.running > 0 and 'a'
      or g.tenants == 0 and 'e'
    if g.kind ~= right then say('BAD: place of group', g.name, g.kind, right) end
    sum('pool', 'active', (right == 'G' or right == 'g' or right == 'a') and 1 or 0)
    sum('pool', 'open', right == 'G' and 1 or 0)
    sum('pool', 'held_n', right == 'g' and 1 or 0)
    sum('pool', 'empty', right == 'e' and 1 or 0)
    check_tally(g.name, g.weights, 2, by_weight[g])
    check_tally(g.name, g.steps, 3, by_step[g])
    count_in(p, g, right and right ~= 'e', right == 'G')
    if g.at then expected[g.at] = true end
    if O.BY_GROUP and right == 'G' then
      expected['P' .. struct_pack('>dd', g.w, g.running) .. O.enc(g.at_v) .. O.enc(g.seq) .. g.name] = true
    end
    O.catch_up(g, p.clock_g)
    say('group', pool, g.name, g.seq, g.w, bits(g.v), bits(g.clock), bits(g.slot_weight), g.waiting,
      g.running, g.tenants)
  end)
  for _, name in ipairs({ 'waiting', 'waiting_keys', 'active', 'open', 'held_n', 'empty', 'tenants_n',
    'quiet_n' }) do
    check('pool', name, p[name])
  end
  check_tally('pool', p.weights, 2, by_weight[p])
  check_tally('pool', p.steps, 3, by_step[p])
  for _, m in ipairs(call('ZRANGE', p.index, 0, -1)) do
    if not expected[m] then say('BAD: place', pool, readable(m)) end
    expected[m] = nil
  end
  for m in pairs(expected) do say('BAD: no place', pool, readable(m)) end
end
for pool in pairs(with_order) do dump_pool(pool) end
return out
