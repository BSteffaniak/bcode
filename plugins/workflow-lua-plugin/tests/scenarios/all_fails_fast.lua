return function(wf)
  local ok, err = pcall(function()
    return wf.all({ wf.step("conformance.fail", "x"), wf.step("conformance.gate", "slow") }):await()
  end)
  if ok then
    return "unreachable"
  end
  return err.code
end
