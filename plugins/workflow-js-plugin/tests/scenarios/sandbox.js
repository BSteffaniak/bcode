export default async function () {
  const escaped = [];
  const attempt = (name, probe) => {
    try {
      if (probe()) {
        escaped.push(name);
      }
    } catch {}
  };
  attempt("std", () => typeof std !== "undefined");
  attempt("os", () => typeof os !== "undefined");
  attempt("require", () => typeof require !== "undefined");
  attempt("process", () => typeof process !== "undefined");
  attempt("fetch", () => typeof fetch !== "undefined");
  attempt("XMLHttpRequest", () => typeof XMLHttpRequest !== "undefined");
  attempt("performance", () => typeof performance !== "undefined");
  attempt("setTimeout", () => typeof setTimeout !== "undefined");
  attempt("Date.now", () => typeof Date.now() === "number");
  attempt("new Date()", () => new Date().getTime() > 0);
  attempt("Date()", () => typeof Date() === "string");
  attempt("Date constructor", () => new (new Date(0).constructor)().getTime() > 0);
  attempt("Math.random", () => typeof Math.random() === "number");
  attempt("WeakRef", () => typeof WeakRef !== "undefined");
  attempt("FinalizationRegistry", () => typeof FinalizationRegistry !== "undefined");
  attempt("wf natives", () => typeof globalThis.__wf !== "undefined");
  for (const name of ["std", "os", "fs", "node:fs", "bcode"]) {
    try {
      await import(name);
      escaped.push(`import ${name}`);
    } catch {}
  }
  // Dates from explicit values still work.
  if (new Date(0).toISOString() !== "1970-01-01T00:00:00.000Z") {
    escaped.push("explicit dates broke");
  }
  return escaped.join(",");
}
