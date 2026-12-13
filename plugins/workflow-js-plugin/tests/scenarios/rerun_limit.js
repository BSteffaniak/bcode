export default async function (wf) {
  for (const n of [1, 2, 3]) {
    await wf.step("conformance.echo", n);
  }
  return "done";
}
