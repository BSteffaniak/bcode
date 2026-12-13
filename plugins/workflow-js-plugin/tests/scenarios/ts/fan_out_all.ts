import type { Handle, Wf } from "../../../wf.d.ts";

export default async function (wf: Wf): Promise<string[]> {
  const gates: Handle<string>[] = ["a", "b", "c"].map((name: string) => wf.step<string>("conformance.gate", name));
  return await wf.all<string>(gates);
}
