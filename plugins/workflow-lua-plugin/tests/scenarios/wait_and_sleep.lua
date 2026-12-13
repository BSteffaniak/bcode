return function(wf)
  local v = wf.wait("approval", { key = "approve" }):await()
  wf.sleep(5000):await()
  return { v = v, slept = wf.now() }
end
