return function(wf)
  local phase = wf.document("phase"):get()
  wf.document("phase"):set(1)
  local function gate()
    return wf.step("conformance.gate", "g", { key = "gate" })
  end
  local function echo()
    return wf.step("conformance.echo", "e", { key = "echo" })
  end
  local handles
  if phase == nil then
    handles = { gate(), echo() }
  else
    handles = { echo(), gate() }
  end
  return wf.all(handles):await()
end
