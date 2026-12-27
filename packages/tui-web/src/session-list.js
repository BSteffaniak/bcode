// The list of sessions and the form for a new one, as plain page elements beside the Canvas.
// The backend decides what a session is called, what it does and whether it opens.
import { BackendError, readBounded } from './browser-session.js';

const RESPONSE_LIMIT = 2 * 1024 * 1024;
const STATES = { waiting: 'Waiting for an answer', running: 'Running', unavailable: 'Cannot be read' };
// The catalog filters bounded windows of candidates, so a page of a search can be empty. Read on
// until there is something to look at, but not through a whole large catalog for one key press.
const WANTED_ROWS = 20;
const MAX_PAGES = 20;

/** POST `body` to a route of the backend and return its answer, or throw a `BackendError`. */
export async function postJson({ base, path, token, body, signal, timeoutMs = 25000, fetch = globalThis.fetch }) {
  const url = new URL(path, base);
  url.searchParams.set('token', token);
  const response = await fetch(url, {
    method: 'POST', headers: { Accept: 'application/json', 'Content-Type': 'application/json' },
    body: JSON.stringify(body), cache: 'no-store', credentials: 'omit', redirect: 'error',
    referrerPolicy: 'no-referrer', signal: AbortSignal.any([signal, AbortSignal.timeout(timeoutMs)]),
  });
  const answer = JSON.parse(await readBounded(response, RESPONSE_LIMIT, signal));
  if (answer.error !== undefined) throw new BackendError(answer);
  return answer;
}

/** `first` is what the newest page shows now. Rows after it were loaded earlier and stay. */
export function mergeRows(first, loaded, key) {
  const last = first.at(-1);
  if (!last) return [];
  const known = new Set(first.map(key));
  return [...first, ...loaded.filter(row => !known.has(key(row)) && row.updated_at_ms <= last.updated_at_ms)];
}

export function relativeTime(then, now, format = new Intl.RelativeTimeFormat(undefined, { numeric: 'auto' })) {
  const seconds = Math.min(0, Math.round((then - now) / 1000));
  for (const [unit, size] of [['year', 31536000], ['month', 2592000], ['day', 86400], ['hour', 3600], ['minute', 60]]) {
    if (-seconds >= size) return format.format(Math.trunc(seconds / size), unit);
  }
  return format.format(0, 'second');
}

/**
 * Show the sessions in `root`, which holds the elements of `index.html`.
 *
 * `request(path, body)` asks the backend, `href(id)` is the address of a session, `open(id)` goes
 * there, and `onError` gets every error before it is shown; it returns true for one it handles.
 */
export function mountSessionList({ root, request, href, open, onRows = () => {}, onError = () => false, pollMs = 5000 }) {
  const document = root.ownerDocument, window = document.defaultView;
  const find = name => root.querySelector(`[data-sessions="${name}"]`);
  const [search, list, more, status, create, dialog, directory, problem, cancel] =
    ['search', 'list', 'more', 'status', 'new', 'dialog', 'directory', 'problem', 'cancel'].map(find);
  const lifetime = new AbortController();
  const { signal } = lifetime;
  const key = row => `${row.id} ${row.location ?? ''}`;
  const items = new Map();
  let rows = [], cursor = null, incomplete = false, launchDirectory = '';
  // A new search supersedes what was asked before; `loading` holds off the regular refresh.
  let generation = 0, loading = false, failed = false, debounce;

  function item(row) {
    let entry = items.get(key(row));
    if (!entry) {
      const element = document.createElement('li'), link = document.createElement('a');
      const part = (tag, name) => {
        const child = document.createElement(tag);
        child.className = name;
        link.append(child);
        return child;
      };
      entry = { element, link, title: part('span', 'title'), state: part('span', 'state'),
        directory: part('span', 'directory'), time: part('time', 'time') };
      link.href = href(row.id);
      element.append(link);
      items.set(key(row), entry);
    }
    entry.title.textContent = row.title;
    entry.state.textContent = STATES[row.state] ?? '';
    entry.state.dataset.state = row.state ?? '';
    entry.directory.textContent = row.location ? `${row.directory} · ${row.location}` : row.directory;
    const time = new Date(row.updated_at_ms);
    entry.time.textContent = relativeTime(row.updated_at_ms, Date.now());
    entry.time.dateTime = time.toISOString();
    entry.time.title = time.toLocaleString();
    return entry;
  }
  function render() {
    const focused = document.activeElement;
    const shown = new Set(rows.map(key));
    for (const [name, entry] of items) {
      if (!shown.has(name)) { entry.element.remove(); items.delete(name); }
    }
    rows.forEach((row, index) => {
      const { element } = item(row);
      if (list.children[index] !== element) list.insertBefore(element, list.children[index] ?? null);
    });
    // An element that moves loses the focus.
    if (focused !== document.activeElement && list.contains(focused)) focused.focus();
    more.hidden = !cursor;
    more.disabled = loading;
    list.setAttribute('aria-busy', String(loading));
    if (failed) return;
    const count = `${rows.length}${cursor ? '+' : ''} ${rows.length === 1 && !cursor ? 'session' : 'sessions'}`;
    status.textContent = loading ? 'Loading sessions…'
      : rows.length === 0 && !cursor ? (search.value.trim() ? 'No session matches.' : 'No sessions yet. Start one with “New session”.')
        : `${count}${incomplete ? '. Some sessions could not be read and are missing.' : ''}`;
    onRows(rows);
  }
  function fail(error) {
    if (signal.aborted || onError(error)) return;
    failed = true;
    status.textContent = error instanceof BackendError && error.detail
      ? error.detail : 'The sessions could not be loaded. Trying again.';
  }
  const ask = after => request('/api/sessions', { filter: search.value, ...(after ? { cursor: after } : {}) });
  function accept(page) {
    failed = false;
    cursor = page.next_cursor ?? null;
    incomplete ||= page.incomplete === true;
    launchDirectory = page.launch_directory ?? '';
  }
  async function load(continued) {
    const current = ++generation;
    const wanted = (continued ? rows.length : 0) + WANTED_ROWS;
    let next = continued ? cursor : null, first = !continued;
    loading = true;
    failed = false;
    render();
    try {
      for (let pages = 0; pages < MAX_PAGES; pages++) {
        const page = await ask(next);
        if (current !== generation || signal.aborted) return;
        if (first) { rows = []; incomplete = false; first = false; }
        accept(page);
        const known = new Set(rows.map(key));
        rows = [...rows, ...page.sessions.filter(row => !known.has(key(row)))];
        next = cursor;
        if (!next || rows.length >= wanted) break;
        render();
      }
    } catch (error) {
      if (current === generation) fail(error);
    } finally {
      if (current === generation && !signal.aborted) { loading = false; render(); }
    }
  }
  // Only the newest page: a session that works or waits was active a moment ago.
  async function refresh() {
    if (loading || document.visibilityState === 'hidden') return;
    if (failed) { await load(false); return; }
    const current = generation;
    try {
      const page = await ask(null);
      if (current !== generation || signal.aborted || loading) return;
      const merged = mergeRows(page.sessions, rows, key);
      // Rows beyond the page keep the continuation that was reached with them. A search can match
      // nothing on its newest page, which says nothing about the rows that were found after it.
      if (page.next_cursor == null) { rows = page.sessions; cursor = null; }
      else if (merged.length > 0) rows = merged;
      launchDirectory = page.launch_directory ?? launchDirectory;
      failed = false;
      render();
    } catch (error) {
      if (current === generation) fail(error);
    }
  }
  const links = () => [...list.querySelectorAll('a')];
  function move(event) {
    if (event.ctrlKey || event.altKey || event.metaKey || event.shiftKey || event.isComposing) return;
    const stops = [search, ...links()], at = stops.indexOf(document.activeElement);
    if (at < 0) return;
    if (event.key === 'Enter' && at === 0) {
      if (!loading && debounce === undefined) stops[1]?.click();
      return;
    }
    const to = { ArrowDown: at + 1, ArrowUp: at - 1 }[event.key];
    if (to === undefined || !stops[to]) return;
    event.preventDefault();
    stops[to].focus();
  }
  async function start(event) {
    event.preventDefault();
    const button = dialog.querySelector('[type="submit"]');
    if (button.disabled) return;
    button.disabled = true;
    problem.textContent = '';
    try {
      const { session_id: id } = await request('/api/sessions/create', { directory: directory.value });
      if (signal.aborted) return;
      dialog.close();
      open(id);
    } catch (error) {
      if (signal.aborted) return;
      if (onError(error)) { dialog.close(); return; }
      problem.textContent = error instanceof BackendError && error.detail
        ? error.detail : 'No answer. The list shows whether the session was started.';
      void refresh();
    } finally {
      button.disabled = false;
    }
  }
  search.addEventListener('input', () => {
    window.clearTimeout(debounce);
    // What was asked for the words before no longer counts.
    generation++;
    loading = true;
    debounce = window.setTimeout(() => { debounce = undefined; void load(false); }, 200);
  }, { signal });
  root.addEventListener('keydown', move, { signal });
  more.addEventListener('click', () => { if (cursor && !loading) void load(true); }, { signal });
  create.addEventListener('click', () => {
    problem.textContent = '';
    directory.value ||= launchDirectory;
    dialog.showModal();
    directory.select();
  }, { signal });
  cancel.addEventListener('click', () => dialog.close(), { signal });
  dialog.querySelector('form').addEventListener('submit', event => { void start(event); }, { signal });
  document.addEventListener('visibilitychange', () => { void refresh(); }, { signal });
  const timer = window.setInterval(() => { void refresh(); }, pollMs);
  search.value = '';
  void load(false);
  return {
    focus: () => search.focus(),
    dispose() {
      lifetime.abort();
      window.clearInterval(timer);
      window.clearTimeout(debounce);
      if (dialog.open) dialog.close();
      list.replaceChildren();
    },
  };
}
