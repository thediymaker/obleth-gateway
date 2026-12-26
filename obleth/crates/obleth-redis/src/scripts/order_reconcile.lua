local sole, fields, held = O.text() == '1', {}, {}
for i = 1, O.number() do fields[i], held[i] = O.text(), O.number() end
local refused = O.enter()
if refused then return { refused } end
local known = O.line_of(O.caller)
if known and O.epoch <= known.epoch then return { O.START_OVER } end
O.expire()
O.void(O.caller, false)
O.replace_holdings(O.caller, fields, held)
if sole and O.live == 1 then
  -- Nobody else to share an order with.
  O.caller, O.grants, O.told, O.more = nil, {}, {}, false
  local out = O.answer()
  O.flush()
  O.wipe(false)
  return out
end
local line = O.line_of(O.caller)
line.epoch, line.seen = O.epoch, now
O.finish()
local out = O.answer()
O.flush()
return out
