const echo = (key, input, needs) => ({ key, kind: "conformance.echo", input, ...(needs ? { needs } : {}) });

export const workflow = {
  name: "conformance-static",
  description: "A static definition exported by a script",
  output_from: "steps.second.output",
  steps: [echo("first", "input"), echo("second", "steps.first.output + 1", ["first"])],
};
