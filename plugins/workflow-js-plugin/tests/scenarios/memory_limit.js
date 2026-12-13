export default async function () {
  const hoard = [];
  for (;;) {
    try {
      hoard.push("x".repeat(1 << 16) + hoard.length);
    } catch {
      // Swallowing the allocation failure does not make room for more.
    }
  }
}
