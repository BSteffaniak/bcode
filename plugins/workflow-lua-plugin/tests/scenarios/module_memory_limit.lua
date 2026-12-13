local hoard = {}
while true do
  hoard[#hoard + 1] = { n = #hoard }
end
return function() end
