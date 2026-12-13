return function(wf)
  local a = wf.step("conformance.echo", 1):await()
  local b = wf.step("conformance.echo", a + 1):await()
  return { a, b }
end
