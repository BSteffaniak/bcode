return function(wf)
  local escaped = {}
  local function attempt(name, probe)
    local ok, reached = pcall(probe)
    if ok and reached then
      escaped[#escaped + 1] = name
    end
  end
  attempt("io", function() return io ~= nil end)
  attempt("os", function() return os ~= nil end)
  attempt("package", function() return package ~= nil end)
  attempt("debug", function() return debug ~= nil end)
  attempt("coroutine", function() return coroutine ~= nil end)
  attempt("require", function() return require ~= nil end)
  attempt("load", function() return load ~= nil end)
  attempt("loadstring", function() return loadstring ~= nil end)
  attempt("loadfile", function() return loadfile ~= nil end)
  attempt("dofile", function() return dofile ~= nil end)
  attempt("collectgarbage", function() return collectgarbage ~= nil end)
  attempt("string.dump", function() return string.dump ~= nil end)
  attempt("string metatable dump", function() return getmetatable("").__index.dump ~= nil end)
  attempt("math.random", function() return math.random ~= nil end)
  attempt("math.randomseed", function() return math.randomseed ~= nil end)
  attempt("wf natives", function() return __wf ~= nil end)
  attempt("require io", function() return require("io") ~= nil end)
  attempt("load chunk", function() return load("return 1")() == 1 end)
  -- Tables are read in key order, so a rerun reads them the same way.
  local function check(name, ok)
    if not ok then
      escaped[#escaped + 1] = name
    end
  end
  local mixed = { [true] = 1, zeta = 1, alpha = 1, [10] = 1, [2.5] = 1, [-1] = 1, [false] = 1 }
  for index = 1, 40 do
    mixed["key" .. index] = 1
    mixed["key" .. index] = nil
  end
  local expected = "-1 2.5 10 alpha zeta false true"
  local function order(iterate)
    local seen = {}
    iterate(function(key)
      seen[#seen + 1] = tostring(key)
    end)
    return table.concat(seen, " ")
  end
  check("pairs order", order(function(visit)
    for key in pairs(mixed) do
      visit(key)
    end
  end) == expected)
  check("next order", order(function(visit)
    for key in next, mixed do
      visit(key)
    end
  end) == expected)
  check("next on an empty table", next({}) == nil)
  local left = 0
  for key in pairs(mixed) do
    mixed[key] = nil
    left = left + 1
  end
  check("clearing while iterating", left == 7 and next(mixed) == nil)
  local custom = setmetatable({}, { __pairs = function() return next, { own = 1 }, nil end })
  for key in pairs(custom) do
    check("__pairs", key == "own")
  end
  local one = { x = 1, [{}] = 1 }
  local count = 0
  for _ in pairs(one) do
    count = count + 1
  end
  check("one table key", count == 2)
  check("table keys", not pcall(pairs, { [{}] = 1, [{}] = 2 }))
  check("pairs of nil", not pcall(pairs, nil))
  -- A mistake raises an error where it is made.
  local function refused(name, call)
    local ok, err = pcall(call)
    check(name, not ok and type(err) == "table" and err.code == "invalid_call")
  end
  refused("a signal with a slash", function() wf.wait("review/approve") end)
  refused("an empty signal key", function() wf.wait("review", { signal_key = "" }) end)
  return table.concat(escaped, ",")
end
