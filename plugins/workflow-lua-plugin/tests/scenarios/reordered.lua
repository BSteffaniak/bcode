return function(wf)
  local phase = wf.document("phase"):get()
  wf.document("phase"):set(1)
  if phase == nil then
    wf.step("conformance.gate", "g"):await()
  else
    wf.step("conformance.echo", "e"):await()
  end
  return "unreachable"
end
