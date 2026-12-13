export default async function (wf) {
  return await wf.allSettled([wf.step("conformance.echo", 1), wf.step("conformance.fail", "x")]);
}
