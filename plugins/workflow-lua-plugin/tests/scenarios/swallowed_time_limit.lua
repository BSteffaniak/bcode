return function()
  local function spin()
    while true do
    end
  end
  pcall(spin)
  xpcall(spin, function(err)
    return err
  end)
  return "survived"
end
