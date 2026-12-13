return function(wf)
  wf.step("conformance.echo", 1):await()
  wf.step("conformance.echo", 2, { key = "named" }):await()
  wf.step("conformance.echo", 3):await()
  return "ok"
end
