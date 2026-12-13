return function()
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
  return table.concat(escaped, ",")
end
