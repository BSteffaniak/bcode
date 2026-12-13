import type { Outline } from "../../../wf.d.ts";

export const outline: Outline = [
  { key: "lint", kind: "agent" },
  { key: "approve", kind: "wait", needs: ["lint"] },
];

export default async function (): Promise<null> {
  return null;
}
