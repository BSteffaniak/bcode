return function(wf)
  return wf.any({ wf.step("conformance.gate", "a"), wf.step("conformance.gate", "b") }):await()
end
