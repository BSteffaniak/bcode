// Types for bcode script workflows in JavaScript and TypeScript.
//
// A script is an ES module run as one durable `bcode.script` task. Its entry point is the
// default export (or `main`) and receives `wf`, also available as a global. Every `wf.*` child
// call returns a `Handle`: awaiting it gives the child's output or throws a `WfError`.
//
// A script runs from the top whenever it resumes, so it must make the same `wf` calls in the
// same order every time. Calls are keyed by their position unless they pass `key`. Calls in
// concurrently running branches must pass `key`: an unkeyed call made while another branch
// waits on unfinished children fails with `script_unkeyed_call`. Effects outside `wf` happen
// again on every
// rerun, and the sandbox has no ambient time or randomness: use `wf.now()`.

/** JSON values that cross the `wf` boundary. */
export type Json = null | boolean | number | string | Json[] | { [key: string]: Json };

/** A JSON Schema. */
export type Schema = { [key: string]: Json };

/** A child task, join or value; awaiting it gives its output. */
export interface Handle<T = Json> extends PromiseLike<T> {
  readonly id: number;
}

/** A failure thrown when awaiting a handle or making an invalid call. */
export interface WfError extends Error {
  /** A stable code: the child's error code, `aborted`, `invalid_call`, ... */
  readonly code: string;
  /** The child's outcome status, such as `failed` or `aborted`. */
  readonly status?: string;
  readonly detail?: Json;
}

/** Options every child call takes. */
export interface ChildOptions {
  /** The child's key; its position among this scope's unkeyed calls when absent. */
  key?: string;
  /** Maximum time the child may take, in milliseconds. For `wait`, its deadline. */
  timeout_ms?: number;
  /** Retries for transient failures. */
  retry?: { max_attempts?: number; initial_backoff_ms?: number; max_backoff_ms?: number };
  /** Schema the child's output must match. */
  output?: Schema;
  /** Overrides the child kind's effect class. */
  effect?: "pure" | "idempotent" | "reconcilable" | "unsafe";
}

/** An agent session. */
export interface AgentSpec extends ChildOptions {
  prompt: string;
  profile?: string;
  model?: string;
  tools?: { allow?: string[]; deny?: string[] };
  context?: "fresh" | "fork" | "shared";
  response?:
    | { type: "text" }
    | { type: "schema"; schema: Schema; max_corrections?: number }
    | { type: "contribute"; field: string };
  input?: Json;
}

/** A definition body for a durable `wf.map`: a step or a block, as in TOML. */
export interface MapSpec extends ChildOptions {
  body: { step: { [field: string]: Json } } | { block: { steps: Json[]; output_from?: string } };
  join?: "all_settled" | "fail_fast" | "any";
  concurrency?: number;
}

export interface WaitOptions extends ChildOptions {
  /** The wait's key within the signal; the child's key when absent. */
  signal_key?: string;
  /** Schema of the signal value. */
  schema?: Schema;
  /** The text shown to whoever answers the gate, such as a question. */
  prompt?: string;
  /** What happens when `timeout_ms` passes first: fail (default) or complete with `null`. */
  on_timeout?: "fail" | "complete";
}

export interface CallOptions extends ChildOptions {
  /** The called definition's exact content hash; the newest pinned when absent. */
  hash?: string;
  params?: Json;
}

export interface StepOptions extends ChildOptions {
  /** The step's static configuration. */
  config?: Json;
  /** The step contract version; the registered version when absent. */
  version?: number;
}

export type Settled<T = Json> =
  | { status: "completed"; value: T }
  | { status: string; error: { code: string; message: string; status?: string; detail?: Json } };

/** A run document: typed JSON shared by the run, changed only when the script commits. */
export interface Document<T = Json> {
  get(): T | null;
  set(value: T): void;
}

/** A join's member: a handle, or a plain value. A promise is neither: await it first. */
export type Member<T> = Handle<T> | (T extends PromiseLike<unknown> ? never : T);

export interface Wf {
  /** The script's input. */
  readonly input: Json;
  /** The run's parameters. */
  readonly params: Json;
  /** A child bcode session. */
  agent<T = Json>(spec: AgentSpec): Handle<T>;
  /** A task of a registered kind, such as a plugin step `shell.exec`. */
  step<T = Json>(kind: string, input?: Json, options?: StepOptions): Handle<T>;
  /** A child run of another definition. */
  call<T = Json>(workflow: string, input?: Json, options?: CallOptions): Handle<T>;
  /**
   * With an async mapper the result is a promise, not a handle: await it, and do not pass it to
   * `all`, `allSettled` or `any`. Calls after an `await` in the mapper need a `key`.
   */
  map<I, T = Json>(
    items: Iterable<I>,
    mapper: (item: I, index: number) => Promise<T>,
    options?: { key?: string },
  ): Promise<T[]>;
  /** Call `mapper` for each item, each in its own key scope, and join the results like `all`. */
  map<I, T = Json>(
    items: Iterable<I>,
    mapper: (item: I, index: number) => Member<T>,
    options?: { key?: string },
  ): Handle<T[]>;
  /** A durable `map` task over a definition body; expressions see `item` and `index`. */
  map<T = Json>(items: Iterable<Json>, spec: MapSpec): Handle<T>;
  /**
   * Wait for a typed signal, delivered to the child's step key. The name must not contain `/`,
   * which separates it from the key when a signal is delivered.
   */
  wait<T = Json>(signal: string, options?: WaitOptions): Handle<T>;
  /** Sleep for milliseconds, or until epoch milliseconds. */
  sleep(duration: number | { until: number }, options?: ChildOptions): Handle<null>;
  /** Every value in order; the first failure aborts the rest and is thrown. */
  all<T = Json>(handles: Iterable<Member<T>>): Handle<T[]>;
  /** Every outcome in order, once all have settled. */
  allSettled<T = Json>(handles: Iterable<Member<T>>): Handle<Settled<T>[]>;
  /** The first value; the rest are aborted. Throws once every member has failed. */
  any<T = Json>(handles: Iterable<Member<T>>): Handle<T>;
  /**
   * The engine clock in epoch milliseconds, the same on every rerun. Recorded by position, or
   * under `key`; in concurrently running branches pass `key`, as for other calls.
   */
  now(options?: { key?: string }): number;
  /** Append a line to the task's log. */
  log(...values: unknown[]): void;
  /** A run document by id. */
  document<T = Json>(id: string): Document<T>;
  readonly WfError: new (error: { code: string; message: string }) => WfError;
}

/** The children a script declares, for previews before it runs. */
export type Outline = { key: string; kind: string; needs?: string[]; label?: string }[];

/** Schemas and a description for the script workflow's definition. */
export interface Meta {
  description?: string;
  input?: Schema;
  output?: Schema;
  params?: Schema;
}

declare global {
  const wf: Wf;
}
