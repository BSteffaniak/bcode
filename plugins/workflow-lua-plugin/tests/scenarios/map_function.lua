return function(wf)
  return wf.map({ 1, 2, 3 }, function(x)
    return wf.step("conformance.echo", x * 10)
  end):await()
end
