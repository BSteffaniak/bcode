-- Draft a change and revise it until a reviewer approves it, or give up after a few rounds.
--
-- Each round waits for a typed `approval` signal keyed `approve-<round>`, delivered to the
-- step `main/approve-<round>`. While it waits the script holds no thread; a signal wakes it,
-- and it reruns from the top, reattaching to the drafts and decisions of earlier rounds by key.

local decision = {
  type = "object",
  required = { "approved" },
  properties = {
    approved = { type = "boolean" },
    note = { type = "string" },
  },
}

return {
  meta = {
    description = "Draft a change and revise it until it is approved",
    input = {
      type = "object",
      required = { "request" },
      properties = {
        request = { type = "string" },
        max_rounds = { type = "integer", minimum = 1 },
      },
    },
  },
  outline = {
    { key = "draft-1", kind = "agent", label = "draft" },
    { key = "approve-1", kind = "wait", needs = { "draft-1" }, label = "approval" },
  },
  main = function(wf)
    local feedback
    for round = 1, wf.input.max_rounds or 3 do
      local draft = wf.agent({
        key = "draft-" .. round,
        prompt = "Draft the change the request describes, addressing any feedback.",
        input = { request = wf.input.request, feedback = feedback },
      }):await()
      local verdict = wf.wait("approval", {
        key = "approve-" .. round,
        schema = decision,
        timeout_ms = 24 * 60 * 60 * 1000,
      }):await()
      wf.log("round", round, verdict.approved and "approved" or "rejected")
      if verdict.approved then
        return { approved = true, rounds = round, draft = draft }
      end
      feedback = verdict.note
    end
    return { approved = false }
  end,
}
