return function()
  while true do
    -- The deadline cannot be caught.
    pcall(function()
      while true do
      end
    end)
  end
end
