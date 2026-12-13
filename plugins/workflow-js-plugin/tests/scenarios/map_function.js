export default async function (wf) {
  return await wf.map([1, 2, 3], (x) => wf.step("conformance.echo", x * 10));
}
