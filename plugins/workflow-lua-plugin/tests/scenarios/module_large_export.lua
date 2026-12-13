local outline = {}
local label = string.rep("x", 60)
for i = 0, 19999 do
  outline[#outline + 1] = { key = "step-" .. i, kind = "agent", label = label }
end
return {
  outline = outline,
  main = function()
    return nil
  end,
}
