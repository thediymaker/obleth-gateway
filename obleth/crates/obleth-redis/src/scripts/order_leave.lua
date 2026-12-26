local ids = {}
for i = 1, O.args('n') do ids[i] = O.args('n') end
local refused = O.begin()
if refused then return { refused } end
local line = O.line_of(O.caller).line
for _, id in ipairs(ids) do
  if O.offers_of(O.caller)[id] then
    O.take_back(O.caller, id)
  else
    local pool = O.drop_place(O.caller, line, id)
    if pool then O.touch(pool) end
  end
end
O.finish()
local out = O.answer()
O.flush()
return out
