export default async function (wf) {
  return await wf.call("conformance-child", 5);
}
