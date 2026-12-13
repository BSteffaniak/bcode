return function()
  local hoard = {}
  local function fill()
    while true do
      hoard[#hoard + 1] = { n = #hoard }
    end
  end
  pcall(fill)
  hoard = {}
  xpcall(fill, function(err)
    return err
  end)
  hoard = {}
  -- An allocation failure inside a host call reaches the script as a host error.
  local doc = wf.document("big")
  doc:set(string.rep("x", 1 << 16))
  pcall(function()
    while true do
      hoard[#hoard + 1] = doc:get()
    end
  end)
  hoard = {}
  return "survived"
end
