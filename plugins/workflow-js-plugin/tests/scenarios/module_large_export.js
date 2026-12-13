const label = "x".repeat(60);
export const outline = Array.from({ length: 20000 }, (_, i) => ({
  key: `step-${i}`,
  kind: "agent",
  label,
}));
export default async function () {
  return null;
}
