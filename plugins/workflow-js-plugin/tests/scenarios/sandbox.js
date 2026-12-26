export default async function (wf) {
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
  attempt("Date prototype", () => typeof Object.getPrototypeOf(Date).now() === "number");
  attempt("Date prototype constructor", () => new (Object.getPrototypeOf(Date))().getTime() > 0);
  attempt("subclassed Date", () => new (class extends Date {})().getTime() > 0);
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
  if (Date.UTC(1970, 0, 2) !== 86400000 || Date.parse("1970-01-02T00:00:00Z") !== 86400000) {
    escaped.push("explicit dates broke");
  }
  // A mistake throws where it is made.
  const refused = (name, call) => {
    try {
      call();
      escaped.push(`${name} was accepted`);
    } catch (error) {
      if (error.code !== "invalid_call") {
        escaped.push(`${name} threw ${error}`);
      }
    }
  };
  const double = async (x) => x * 2;
  refused("wf.all of a promise", () => wf.all([1, wf.map([1], double)]));
  refused("wf.allSettled of a promise", () => wf.allSettled([wf.map([1], double)]));
  refused("wf.any of a promise", () => wf.any([wf.map([1], double)]));
  refused("wf.all of a nested promise", () => wf.all([{ later: double(1) }]));
  refused("a handle in an input", () => wf.step("conformance.echo", { handle: wf.all([1]) }));
  refused("a signal with a slash", () => wf.wait("review/approve"));
  refused("an empty signal key", () => wf.wait("review", { signal_key: "" }));
  const doubled = await wf.map([1, 2], double);
  if (JSON.stringify(doubled) !== "[2,4]") {
    escaped.push("an awaited async map broke");
  }
  return escaped.join(",");
}
