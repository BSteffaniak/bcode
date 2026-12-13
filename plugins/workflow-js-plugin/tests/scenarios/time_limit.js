export default async function () {
  for (;;) {
    // Interrupts cannot be caught.
    try {
      for (;;) {}
    } catch {}
  }
}
