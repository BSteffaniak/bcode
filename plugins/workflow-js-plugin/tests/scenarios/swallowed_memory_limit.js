export default async function () {
  let hoard = [];
  // Small values fill the heap so tightly that even the error object cannot be allocated.
  const fill = () => {
    for (;;) {
      hoard.push({ n: hoard.length });
    }
  };
  try {
    fill();
  } catch {}
  hoard = [];
  try {
    await (async () => fill())();
  } catch {}
  hoard = [];
  await Promise.resolve()
    .then(fill)
    .catch(() => {});
  hoard = [];
  return "survived";
}
