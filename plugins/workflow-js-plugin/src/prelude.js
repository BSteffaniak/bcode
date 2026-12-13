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

  const handleId = (value) => {
    if (value instanceof Handle) {
      return value.id;
    }
    return reply(native.value(JSON.stringify(value === undefined ? null : value)));
  };

  const spawn = (request) => new Handle(reply(native.spawn(JSON.stringify(request))));

  const joined = (how) => (handles) =>
    new Handle(reply(native.join(JSON.stringify(Array.from(handles, handleId)), how)));

  const all = joined("all");

  const document = (id) =>
    Object.freeze({
      get: () => reply(native.docGet(String(id))),
      set: (value) => {
        reply(native.docSet(String(id), JSON.stringify(value === undefined ? null : value)));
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
    allSettled: joined("all_settled"),
    any: joined("any"),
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
  Object.setPrototypeOf(SandboxDate, RealDate);
  SandboxDate.prototype = RealDate.prototype;
  SandboxDate.now = ambient;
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
