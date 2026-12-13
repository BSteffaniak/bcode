export default async function (wf) {
  const phase = wf.document("phase").get();
  wf.document("phase").set(1);
  if (phase === null) {
    await wf.step("conformance.gate", "g");
  } else {
    await wf.step("conformance.echo", "e");
  }
  return "unreachable";
}
