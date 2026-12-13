export default async function (wf) {
  return await wf.any([wf.step("conformance.gate", "a"), wf.step("conformance.gate", "b")]);
}
