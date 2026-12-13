return {
  outline = {
    { key = "lint", kind = "agent" },
    { key = "approve", kind = "wait", needs = { "lint" } },
  },
  main = function()
    return nil
  end,
}
