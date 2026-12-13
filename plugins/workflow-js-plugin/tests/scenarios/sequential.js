export default async function (wf) {
  const a = await wf.step("conformance.echo", 1);
  const b = await wf.step("conformance.echo", a + 1);
  return [a, b];
}
