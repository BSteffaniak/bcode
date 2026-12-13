export default async function (wf) {
  const gates = ["a", "b", "c"].map((name) => wf.step("conformance.gate", name));
  return await wf.all(gates);
}
