import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

// The sources are modules without a package; a directory of .mjs files makes Node read them so.
const directory = await mkdtemp(join(tmpdir(), 'bcode-session-list-'));
const load = async name => {
  const source = await readFile(new URL(`../src/${name}.js`, import.meta.url), 'utf8');
  await writeFile(join(directory, `${name}.mjs`), source.replaceAll(/from '\.\/([\w-]+)\.js'/g, "from './$1.mjs'"));
  return join(directory, `${name}.mjs`);
};
await load('browser-session');
const { mergeRows, relativeTime } = await import(await load('session-list'));
const { launchToken, ownFrames } = await import(await load('launch-token'));
await rm(directory, { recursive: true });

const row = (id, updated_at_ms) => ({ id, updated_at_ms });
const id = value => value.id;

test('the newest page replaces its part of the list and keeps what was loaded after it', () => {
  const loaded = [row('a', 9), row('b', 8), row('c', 7), row('d', 3), row('e', 2)];
  // `d` worked again and `b` was deleted; `e` is older than what the page covers.
  const merged = mergeRows([row('d', 10), row('a', 9), row('c', 7)], loaded, id);
  assert.deepEqual(merged.map(id), ['d', 'a', 'c', 'e']);
  assert.deepEqual(mergeRows([], loaded, id), []);
});

test('times are relative and never in the future', () => {
  const format = new Intl.RelativeTimeFormat('en', { numeric: 'auto' });
  const now = 1_000_000_000_000;
  assert.equal(relativeTime(now + 5000, now, format), 'now');
  assert.equal(relativeTime(now - 59_000, now, format), 'now');
  assert.equal(relativeTime(now - 3 * 60_000, now, format), '3 minutes ago');
  assert.equal(relativeTime(now - 26 * 3_600_000, now, format), 'yesterday');
});

function browser() {
  const channels = new Set();
  return class {
    constructor() { this.listeners = []; channels.add(this); }
    addEventListener(_type, listener) { this.listeners.push(listener); }
    postMessage(data) {
      for (const other of channels) if (other !== this) queueMicrotask(() => { for (const listener of other.listeners) listener({ data }); });
    }
  };
}
function tab(Channel, { shared = true, values = new Map() } = {}) {
  const storage = { getItem: key => values.get(key) ?? null, setItem: (key, value) => values.set(key, value), removeItem: key => values.delete(key) };
  return { values, launch: launchToken({ shared, Channel, storage: () => storage, waitMs: 20 }) };
}

test('a reload keeps the token and a new tab gets it from one that is open', async () => {
  const Channel = browser();
  const first = tab(Channel);
  assert.equal(await first.launch.obtain(), false, 'nobody has a token');
  first.launch.accept('secret');
  const reloaded = tab(browser(), { values: first.values });
  assert.equal(await reloaded.launch.obtain() && reloaded.launch.token, 'secret');
  const second = tab(Channel);
  assert.equal(await second.launch.obtain() && second.launch.token, 'secret');
});

test('a refused token is replaced by a newer one and never offered again', async () => {
  const Channel = browser();
  const old = tab(Channel), stale = tab(Channel), current = tab(Channel);
  old.launch.accept('old');
  stale.launch.accept('old');
  assert.equal(await old.launch.renew(), false, 'the other tab has only the refused token');
  assert.equal(old.values.size, 0);
  current.launch.accept('new');
  assert.equal(await old.launch.renew() && old.launch.token, 'new');
});

test('a page knows whether all of its frames are of its own origin', () => {
  const page = (parent, foreign = false) => {
    const view = { location: { get href() { if (foreign) throw new DOMException('cross-origin', 'SecurityError'); return 'http://127.0.0.1:1/'; } } };
    view.parent = parent ?? view;
    return view;
  };
  assert.equal(ownFrames(page()), true, 'not framed');
  assert.equal(ownFrames(page(page())), true);
  assert.equal(ownFrames(page(page(undefined, true))), false, 'the top page is foreign');
  assert.equal(ownFrames(page(page(page(), true))), false, 'a page in between is foreign');
});

test('a page on another origin keeps the token to itself', async () => {
  const Channel = browser();
  const hosted = tab(Channel, { shared: false });
  hosted.launch.accept('secret');
  assert.equal(hosted.launch.token, 'secret');
  assert.equal(hosted.values.size, 0);
  assert.equal(await tab(Channel).launch.obtain(), false);
});
