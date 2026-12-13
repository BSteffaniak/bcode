export default async function () {
  const spin = async () => {
    for (;;) {}
  };
  try {
    for (;;) {}
  } catch {}
  try {
    await spin();
  } catch {}
  await spin().catch(() => {});
  return "survived";
}
