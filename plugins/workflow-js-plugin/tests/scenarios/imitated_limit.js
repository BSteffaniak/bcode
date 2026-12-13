export default async function () {
  for (const message of [
    "out of memory",
    "interrupted",
    "not enough memory",
    "the script ran past its time limit",
  ]) {
    // An allocation failure that cannot build its error object throws null.
    try {
      throw null;
    } catch {}
    try {
      throw new Error(message);
    } catch {}
    try {
      throw Object.assign(new Error(message), { name: "InternalError" });
    } catch {}
  }
  throw new Error("out of memory (imitated)");
}
