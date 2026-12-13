return function(wf)
  wf.log("hello")
  local now = wf.now()
  wf.document("note"):set({ n = wf.input.n })
  return { input = wf.input, params = wf.params, now = now, doc = wf.document("note"):get() }
end
