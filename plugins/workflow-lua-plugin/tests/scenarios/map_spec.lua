return function(wf)
  return wf.map({ 1, 2 }, {
    body = { step = { key = "e", kind = "conformance.echo", input = "item" } },
    join = "fail_fast",
  }):await()
end
