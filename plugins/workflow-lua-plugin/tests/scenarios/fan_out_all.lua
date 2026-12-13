return function(wf)
  local gates = {}
  for _, name in ipairs({ "a", "b", "c" }) do
    gates[#gates + 1] = wf.step("conformance.gate", name)
  end
  return wf.all(gates):await()
end
