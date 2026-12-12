// Review changed files in parallel, then merge the reviews into one report.
//
// The per-file reviews run as one durable `map` task while a second agent looks across all the
// files; `wf.all` waits for both. The script suspends there without holding a thread and reruns
// from the top once both have finished, reattaching to them by key.

export const meta = {
  description: "Review each changed file with its own agent, then merge the reviews",
  input: {
    type: "object",
    required: ["files"],
    properties: { files: { type: "array", items: { type: "string" }, minItems: 1 } },
  },
};

export const outline = [
  { key: "reviews", kind: "map", label: "review each file" },
  { key: "risks", kind: "agent", label: "find cross-file risks" },
  { key: "report", kind: "agent", needs: ["reviews", "risks"] },
];

const findings = {
  type: "object",
  required: ["file", "findings"],
  properties: {
    file: { type: "string" },
    findings: { type: "array", items: { type: "string" } },
  },
};

export default async function (wf) {
  const { files } = wf.input;
  const [reviews, risks] = await wf.all([
    wf.map(
      files,
      {
        body: {
          step: {
            key: "review",
            kind: "agent",
            prompt: "Review this file for correctness problems.",
            input: "{'file': item}",
            response: { type: "schema", schema: findings },
          },
        },
        join: "all_settled",
        concurrency: 4,
      },
      { key: "reviews" },
    ),
    wf.agent({
      key: "risks",
      prompt: "List the riskiest interactions between changes in these files.",
      input: { files },
    }),
  ]);
  wf.log(`reviewed ${files.length} files`);
  return await wf.agent({
    key: "report",
    prompt: "Merge these reviews into one report. Mention files whose review failed.",
    input: { reviews, risks },
  });
}
