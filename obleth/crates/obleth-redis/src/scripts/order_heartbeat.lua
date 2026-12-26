local gateway = ARGV[6]
local ordered = O.beat(gateway, now + O.number())
return { O.live, ordered and 1 or 0 }
