return function()
  local hoard = {}
  while true do
    -- Swallowing the allocation failure does not make room for more.
    pcall(function()
      hoard[#hoard + 1] = string.rep("x", 65536) .. #hoard
    end)
  end
end
