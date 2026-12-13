export default async function (wf) {
  wf.log("hello");
  const now = wf.now();
  wf.document("note").set({ n: wf.input.n });
  return { input: wf.input, params: wf.params, now, doc: wf.document("note").get() };
}
