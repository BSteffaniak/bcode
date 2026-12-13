export const outline = [
  { key: "lint", kind: "agent" },
  { key: "approve", kind: "wait", needs: ["lint"] },
];

export default async function () {
  return null;
}
