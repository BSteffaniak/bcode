return function(wf)
  for n = 1, 3 do
    wf.step("conformance.echo", n):await()
  end
  return "done"
end
