// The `wf` API and sandbox for script workflows, evaluated before the script's module.
//
// Every call goes through the natives the host installs as `globalThis.__wf`, which exchange
// JSON. A handle is a thenable: awaiting it asks the host for its state, and a handle that needs
// unfinished children never settles, so the execution stops there and runs again from the top
// once they have.
//
// Evaluates to the function the host calls to run an entry point.
(() => {
  "use strict";
  const native = globalThis.__wf;
  delete globalThis.__wf;

  const reply = (text) => {
    const parsed = JSON.parse(text);
    if (parsed.err !== undefined) {
      throw new WfError(parsed.err);
    }
    return parsed.ok;
  };

  class WfError extends Error {
    constructor(error) {
      super(error.message);
      this.name = "WfError";
      this.code = error.code;
      this.status = error.status;
      this.detail = error.detail;
    }
  }

  class Handle {
    #id;
    constructor(id) {
      this.#id = id;
    }
    get id() {
      return this.#id;
    }
    then(resolve, reject) {
      const state = JSON.parse(native.await(this.#id));
      if (state.s === "ready") {
        resolve(state.v);
      } else if (state.s === "failed" || state.s === "error") {
        reject(new WfError(state.e));
      }
      // Pending: never settle. The host reruns the script once the children settle.
    }
  }

  // `value` as the JSON a call stores. JSON.stringify would turn a promise, and a handle nobody
  // awaited, into `{}` without a word.
  const json = (call, value) =>
    JSON.stringify(value === undefined ? null : value, (_key, part) => {
      if (part !== null && typeof part === "object" && typeof part.then === "function") {
        throw new WfError({
          code: "invalid_call",
          message:
            part instanceof Handle
              ? `${call} got a value holding a handle that was not awaited: await it first`
              : `${call} got a Promise, which has no value yet: await it first, or join ` +
                "promises with Promise.all",
        });
      }
      return part;
    });

  const spawn = (request) =>
    new Handle(reply(native.spawn(json(`wf.${request.op}`, request))));

  const joined = (name, how) => {
    const member = (value) =>
      value instanceof Handle ? value.id : reply(native.value(json(name, value)));
    return (handles) =>
      new Handle(reply(native.join(JSON.stringify(Array.from(handles, member)), how)));
  };

  const all = joined("wf.all", "all");

  const document = (id) =>
    Object.freeze({
      get: () => reply(native.docGet(String(id))),
      set: (value) => {
        reply(native.docSet(String(id), json("document.set", value)));
      },
    });

  const format = (value) => {
    if (typeof value === "string") {
      return value;
    }
    if (value instanceof Error) {
      return `${value.name}: ${value.message}`;
    }
    try {
      return JSON.stringify(value) ?? String(value);
    } catch {
      return String(value);
    }
  };

  const logAt = (level) => (...values) => native.log(level, values.map(format).join(" "));

  const wf = Object.freeze({
    get input() {
      return reply(native.input());
    },
    get params() {
      return reply(native.params());
    },
    agent: (spec) => spawn({ ...spec, op: "agent" }),
    step: (kind, input, options) =>
      spawn({ ...options, op: "step", kind, input: input === undefined ? null : input }),
    call: (workflow, input, options) =>
      spawn({ ...options, op: "call", workflow, input: input === undefined ? null : input }),
    map: (items, mapper, options) => {
      const list = Array.from(items);
      if (typeof mapper !== "function") {
        return spawn({ ...options, ...mapper, op: "map", items: list });
      }
      const scope = reply(native.openScope(options?.key ?? null));
      const results = list.map((item, index) => {
        native.enter(scope, index);
        try {
          return mapper(item, index);
        } finally {
          native.leave();
        }
      });
      // An async mapper gives promises, which no durable join can hold: the result is then a
      // promise too, and must be awaited before it is passed on.
      if (results.every((result) => result instanceof Handle || typeof result?.then !== "function")) {
        return all(results);
      }
      return Promise.all(results);
    },
    wait: (signal, options) => spawn({ ...options, op: "wait", signal }),
    sleep: (duration, options) =>
      spawn(
        typeof duration === "number"
          ? { ...options, op: "sleep", duration_ms: duration }
          : { ...options, ...duration, op: "sleep" },
      ),
    all,
    allSettled: joined("wf.allSettled", "all_settled"),
    any: joined("wf.any", "any"),
    now: (options) => reply(native.now(options?.key ?? null)),
    log: logAt("info"),
    document,
    WfError,
  });

  // No ambient randomness.
  Math.random = () => {
    throw new Error("Math.random is unavailable in script workflows");
  };

  // No ambient time: `new Date()`, `Date()` and `Date.now()` throw. Dates from explicit values
  // still work; `wf.now()` is the clock.
  const RealDate = Date;
  const ambient = () => {
    throw new Error("the current time is unavailable; use wf.now()");
  };
  function SandboxDate(...args) {
    if (!new.target || args.length === 0) {
      ambient();
    }
    return Reflect.construct(RealDate, args, new.target);
  }
  // The real constructor must not be reachable from the sandboxed one, so it is not its
  // prototype: its other static functions are copied.
  SandboxDate.prototype = RealDate.prototype;
  for (const [name, value] of [
    ["parse", RealDate.parse],
    ["UTC", RealDate.UTC],
    ["now", ambient],
  ]) {
    Object.defineProperty(SandboxDate, name, { value, writable: true, configurable: true });
  }
  Object.defineProperty(RealDate.prototype, "constructor", {
    value: SandboxDate,
    writable: true,
    configurable: true,
  });
  globalThis.Date = SandboxDate;

  globalThis.wf = wf;
  globalThis.console = Object.freeze({
    debug: logAt("debug"),
    log: logAt("info"),
    info: logAt("info"),
    warn: logAt("warn"),
    error: logAt("error"),
  });

  return async (entry) => entry(wf);
})()
