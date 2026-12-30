local ids = {}
for i = 1, O.args('n') do ids[i] = O.args('n') end
local refused = O.begin()
if refused then return { refused } end
O.let_go(ids)
O.finish()
local out = O.answer()
O.flush()
return out
