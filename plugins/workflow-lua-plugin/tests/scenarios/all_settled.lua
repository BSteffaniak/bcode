return function(wf)
  return wf.all_settled({ wf.step("conformance.echo", 1), wf.step("conformance.fail", "x") }):await()
end
