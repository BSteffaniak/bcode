-- The `wf` API and sandbox for script workflows, run before the script's chunk.
--
-- Every call goes through the natives the host installs as `__wf`. Natives return a value, or
-- `nil` and an error table, which becomes a Lua error. Awaiting a handle whose children have
-- not finished halts the execution: the error unwinds the script, `pcall` and `xpcall` cannot
-- catch it, and the script runs again from the top once those children settle.
local native = __wf
__wf = nil

local raw_xpcall, raw_error = xpcall, error
local pack, unpack = table.pack, table.unpack
local MEMORY = "not enough memory"

-- Lua turns any error whose value is exactly its allocation-failure message into an allocation
-- failure. A script raising that message gets it marked as its own instead, so only the
-- interpreter can report running out of memory.
local function own(message)
  if rawequal(message, MEMORY) then
    return MEMORY .. " (raised by the script)"
  end
  return message
end

error = function(message, level)
  if level == nil then
    level = 1
  end
  if type(level) == "number" and level > 0 then
    level = level + 1
  end
  raw_error(own(message), level)
end

assert = function(value, message, ...)
  if value then
    return value, message, ...
  end
  if message == nil then
    message = "assertion failed!"
  end
  raw_error(own(message), 0)
end

local Error = {}
Error.__index = Error
Error.__tostring = function(err)
  return tostring(err.code) .. ": " .. tostring(err.message)
end

local function raise(err)
  raw_error(setmetatable(err, Error), 3)
end

local function call(value, err)
  if err ~= nil then
    raise(err)
  end
  return value
end

-- Call `f` protected, with `handler` as its message handler when given. Every raised error
-- passes through the message handler; an allocation failure inside the interpreter does not,
-- which tells a genuine one apart from a script raising the same message. Allocation failures,
-- genuine ones and those a host call reports, mark the memory limit as breached.
local function protect(f, handler, ...)
  local raised = false
  local function observe(err)
    raised = true
    if native.is_memory_error(err) then
      native.exhausted()
    end
    if handler ~= nil then
      return handler(err)
    end
    return err
  end
  local outcome = pack(raw_xpcall(f, observe, ...))
  if not outcome[1] and not raised and outcome[2] == MEMORY then
    native.exhausted()
  end
  return outcome
end

-- Rethrow what a script must not survive: a halt (suspension, a limit, a diverged rerun).
local function guard(outcome)
  if not outcome[1] and native.halted() then
    raw_error(outcome[2], 0)
  end
  return unpack(outcome, 1, outcome.n)
end

pcall = function(f, ...)
  return guard(protect(f, nil, ...))
end

xpcall = function(f, handler, ...)
  return guard(protect(f, handler, ...))
end

local Handle = {}
Handle.__index = Handle

local function handle(id)
  return setmetatable({ id = id }, Handle)
end

function Handle:await()
  local state, value = native.await(self.id)
  if state == "ready" then
    return value
  elseif state == "pending" then
    native.suspend()
    raw_error("script suspended", 0)
  end
  raise(value)
end

local function handle_id(value)
  if getmetatable(value) == Handle then
    return value.id
  end
  return call(native.value(value))
end

local function spawn(request)
  return handle(call(native.spawn(request)))
end

local function merge(into, from)
  for key, value in pairs(from or {}) do
    into[key] = value
  end
  return into
end

local function joined(how)
  return function(handles)
    local ids = {}
    for index, value in ipairs(handles) do
      ids[index] = handle_id(value)
    end
    return handle(call(native.join(ids, how)))
  end
end


local function log_at(level)
  return function(...)
    local parts = pack(...)
    local rendered = {}
    for index = 1, parts.n do
      rendered[index] = tostring(parts[index])
    end
    native.log(level, table.concat(rendered, " "))
  end
end

local all = joined("all")

wf = {
  input = native.input(),
  params = native.params(),
  agent = function(spec)
    return spawn(merge({ op = "agent" }, spec))
  end,
  step = function(kind, input, options)
    return spawn(merge({ op = "step", kind = kind, input = input }, options))
  end,
  call = function(workflow, input, options)
    return spawn(merge({ op = "call", workflow = workflow, input = input }, options))
  end,
  map = function(items, mapper, options)
    if type(mapper) ~= "function" then
      return spawn(merge(merge({ op = "map", items = items }, options), mapper))
    end
    local scope = call(native.open_scope((options or {}).key))
    local results = {}
    for index, item in ipairs(items) do
      native.enter(scope, index - 1)
      local outcome = protect(mapper, nil, item, index)
      native.leave()
      if not outcome[1] then
        raw_error(outcome[2], 0)
      end
      results[index] = outcome[2]
    end
    return all(results)
  end,
  wait = function(signal, options)
    return spawn(merge({ op = "wait", signal = signal }, options))
  end,
  sleep = function(duration, options)
    if type(duration) == "number" then
      return spawn(merge({ op = "sleep", duration_ms = duration }, options))
    end
    return spawn(merge(merge({ op = "sleep" }, options), duration))
  end,
  all = all,
  all_settled = joined("all_settled"),
  any = joined("any"),
  await = function(value)
    return value:await()
  end,
  now = function(options)
    return call(native.now(options and options.key))
  end,
  log = log_at("info"),
  -- `doc:get()` and `doc:set(value)`; the dot forms `doc.get()` and `doc.set(value)` work too.
  document = function(id)
    local doc = {}
    doc.get = function()
      return call(native.doc_get(id))
    end
    doc.set = function(first, ...)
      local value = first
      if first == doc and select("#", ...) > 0 then
        value = ...
      end
      call(native.doc_set(id, value))
    end
    return doc
  end,
}

print = log_at("info")
