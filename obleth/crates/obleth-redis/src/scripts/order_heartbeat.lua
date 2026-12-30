local gateway = ARGV[6]
local ordered = O.beat(gateway, now + O.args('n'))
return { O.live, ordered and 1 or 0, O.taken, O.lapsed, O.refunded, O.voided }
