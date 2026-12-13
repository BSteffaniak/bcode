export default async function (wf) {
  const v = await wf.wait("approval", { key: "approve" });
  await wf.sleep(5000);
  return { v, slept: wf.now() };
}
