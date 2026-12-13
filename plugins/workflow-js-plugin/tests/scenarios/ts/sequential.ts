import type { Wf } from "../../../wf.d.ts";

interface Pair {
  first: number;
  second: number;
}

export default async function (wf: Wf): Promise<number[]> {
  const first = (await wf.step<number>("conformance.echo", 1)) as number;
  const pair: Pair = { first, second: (await wf.step<number>("conformance.echo", first + 1)) as number };
  return [pair.first, pair.second];
}
