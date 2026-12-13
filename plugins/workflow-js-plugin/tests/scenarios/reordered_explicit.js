export default async function (wf) {
  const phase = wf.document("phase").get();
  wf.document("phase").set(1);
  const gate = () => wf.step("conformance.gate", "g", { key: "gate" });
  const echo = () => wf.step("conformance.echo", "e", { key: "echo" });
  const handles = phase === null ? [gate(), echo()] : [echo(), gate()];
  return await wf.all(handles);
}
