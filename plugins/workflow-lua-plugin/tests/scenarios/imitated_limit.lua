return function()
  for _, message in ipairs({
    "out of memory",
    "interrupted",
    "not enough memory",
    "the script ran past its time limit",
  }) do
    pcall(error, message)
    pcall(error, message, 0)
    xpcall(error, function(err)
      return err
    end, message)
  end
  error("not enough memory (imitated)", 0)
end
