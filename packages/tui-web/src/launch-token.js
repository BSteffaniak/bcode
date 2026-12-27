// The launch token of `bcode web` in the tabs of one browser. A tab keeps it in its session storage
// for its reloads, and a new tab gets it from one that is open. Browsers can write session storage
// into their profile; the token ends with its `bcode web`.
const KEY = 'bcode-launch-token';

/**
 * Whether every page that this one is framed by, if any, has its origin. The address of a page of
 * another origin cannot be read.
 */
export function ownFrames(page = globalThis) {
  try {
    for (let at = page; at.parent !== at; at = at.parent) void at.parent.location.href;
    return true;
  } catch { return false; }
}

/**
 * `shared` is false for a page that has a backend of another origin, or is framed by a page of
 * one. The token then stays in the memory of this page: it is not stored, and neither asked of
 * other tabs nor given to them.
 */
export function launchToken({ shared, storage = () => globalThis.sessionStorage, Channel = globalThis.BroadcastChannel, waitMs = 1000 }) {
  // Tokens that the backend refused, such as those of an earlier launch on the same port.
  const refused = new Set();
  let token;
  const channel = shared && Channel ? new Channel(KEY) : undefined;
  const waiting = new Set();
  channel?.addEventListener('message', ({ data }) => {
    if (Array.isArray(data?.except)) {
      if (token && !data.except.includes(token)) channel.postMessage({ token });
    } else if (typeof data?.token === 'string') for (const take of waiting) take(data.token);
  });
  function store(value) {
    token = value;
    if (!shared) return;
    // Without storage the token lasts until the page is left.
    try {
      if (value) storage().setItem(KEY, value);
      else storage().removeItem(KEY);
    } catch { /* storage is off */ }
  }
  function stored() {
    if (!shared) return undefined;
    try { return storage().getItem(KEY) ?? undefined; } catch { return undefined; }
  }
  const ask = () => channel && new Promise(resolve => {
    const finish = value => { clearTimeout(timer); waiting.delete(take); resolve(value); };
    const take = value => { if (!refused.has(value)) finish(value); };
    const timer = setTimeout(finish, waitMs);
    waiting.add(take);
    channel.postMessage({ except: [...refused] });
  });
  return {
    get token() { return token; },
    /** Use the token of a launch. */
    accept: store,
    /** Whether there is a token, if need be from another tab. */
    async obtain() {
      token ??= stored();
      if (!token) {
        const found = await ask();
        // One of a launch can have come in the meantime.
        if (found && !token) store(found);
      }
      return Boolean(token);
    },
    /** The backend refused the token: whether another tab has a newer one. */
    async renew() {
      if (token) refused.add(token);
      store(undefined);
      return this.obtain();
    },
  };
}
