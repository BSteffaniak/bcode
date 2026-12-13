-- The `wf` API and sandbox for script workflows, run before the script's chunk.
--
-- Every call goes through the natives the host installs as `__wf`. Natives return a value, or
-- `nil` and an error table, which becomes a Lua error. Awaiting a handle whose children have
-- not finished halts the execution: the error unwinds the script, `pcall` and `xpcall` cannot
-- catch it, and the script runs again from the top once those children settle.
local native = __wf
__wf = nil

local raw_pcall, raw_xpcall, raw_error = pcall, xpcall, error
local pack, unpack = table.pack, table.unpack
local MEMORY = "not enough memory"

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

-- Rethrow what a script must not survive: a halt (suspension, a limit, a diverged rerun) or
-- an allocation failure.
local function guard(ok, ...)
  if not ok then
    local err = ...
    if err == MEMORY then
      native.exhausted()
    end
    if native.halted() then
      raw_error(err, 0)
    end
  end
  return ok, ...
end

pcall = function(f, ...)
  return guard(raw_pcall(f, ...))
end

xpcall = function(f, handler, ...)
  local function observe(err)
    if err == MEMORY then
      native.exhausted()
    end
    return handler(err)
  end
  return guard(raw_xpcall(f, observe, ...))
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
      local outcome = pack(raw_pcall(mapper, item, index))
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
  now = function()
    return call(native.now())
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
