local function echo(key, input, needs)
  return { key = key, kind = "conformance.echo", input = input, needs = needs }
end

return {
  workflow = {
    name = "conformance-static",
    description = "A static definition exported by a script",
    output_from = "steps.second.output",
    steps = {
      echo("first", "input"),
      echo("second", "steps.first.output + 1", { "first" }),
    },
  },
}
