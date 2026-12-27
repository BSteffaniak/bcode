import init, * as wasm from './bcode_tui_web.js';
import { mountInteractiveSurface } from './interactive-surface.js';
import { mountBrowserSession, commitSemanticRegions, createBrowserPlatformPorts, backendBase, BackendError } from './browser-session.js';
import { mountSessionList, postJson } from './session-list.js';
import { launchToken, ownFrames } from './launch-token.js';

const element = id => document.getElementById(id);
const status = element('status');
const retry = element('retry-submission');
const refresh = element('refresh-session');
const acknowledge = element('acknowledge-control');
const semantics = element('semantics');
// The view that is shown: the list, one session, or why there is neither.
function show(view, title) {
  for (const [id, name] of [['sessions', 'list'], ['surface', 'session'], ['notice', 'notice']]) element(id).hidden = name !== view;
  element('session-controls').hidden = view === 'list';
  refresh.hidden = view !== 'session';
  document.title = `${title} · Bcode`;
}
function setControls(state = {}) {
  retry.hidden = !state.unresolvedSubmission;
  retry.disabled = !host || !state.unresolvedSubmission;
  acknowledge.hidden = !state.controlUncertain;
  acknowledge.disabled = !host || !state.controlUncertain;
  refresh.disabled = !host;
}
function runExplicit(operation) {
  const current = generation, active = host;
  retry.disabled = refresh.disabled = acknowledge.disabled = true;
  void operation().then(() => { if (current === generation && host === active) active?.focus(); }).catch(() => {
    if (current !== generation || host !== active) return;
    status.textContent = 'Operation unresolved. Draft retained. Refresh before another control; retry submission sends its original identity.';
  }).finally(() => { if (current === generation && host === active && host) setControls(lastState); });
}
retry.addEventListener('click', () => { if (host) runExplicit(() => host.retrySubmission()); });
refresh.addEventListener('click', () => { if (host) runExplicit(() => host.refresh()); });
acknowledge.addEventListener('click', () => { if (host) runExplicit(() => host.acknowledgeControl()); });
element('try-again').addEventListener('click', () => { void route(); });
let host, mounting, lifetime, list;
let generation = 0;
let lastState = {};
// Drafts and unresolved submissions by session, so that switching loses neither. Memory-only.
const recoveryStates = new Map();
const titles = new Map();
// The backend is chosen once; the address only names it so that it survives a reload.
const backendOrigin = new URLSearchParams(location.hash.slice(1)).get('backend') ?? undefined;
// Never accept a URL-supplied allowlist that could authorize token exfiltration.
const allowedBackendOrigins = globalThis.bcodeTuiConfig?.allowedBackendOrigins ?? [];
// A page of somebody else's origin may share it with other pages, and a page of another origin that
// frames this one decides what the reader sees of it: there the token stays here.
const launch = launchToken({ shared: backendOrigin === undefined && ownFrames() });

// The part of the address after `#` is not sent to the server that has the assets.
function address(session) {
  const params = new URLSearchParams();
  if (session) params.set('session', session);
  if (backendOrigin !== undefined) params.set('backend', backendOrigin);
  return `#${params}`;
}
/** The session that the address names. Takes a launch token out of it, wherever it stands. */
function readAddress() {
  const params = new URLSearchParams(location.hash.slice(1)), query = new URLSearchParams(location.search);
  const session = params.get('session') ?? query.get('session') ?? undefined;
  const token = params.get('token') ?? query.get('token');
  if (token) launch.accept(token);
  if (token || query.has('token') || query.has('session')) {
    query.delete('token');
    query.delete('session');
    history.replaceState(null, '', `${location.pathname}${query.size ? `?${query}` : ''}${address(session)}`);
  }
  return session;
}

function notice(title, message) {
  show('notice', title);
  element('notice-title').textContent = title;
  element('notice-message').textContent = message;
  status.textContent = '';
  element('try-again').focus();
}
const REFUSALS = {
  session_not_found: 'Session not found',
  session_deleting: 'Session not found',
  session_active_elsewhere: 'Session in use elsewhere',
  session_incompatible_active_client: 'Session in use elsewhere',
  session_repair_required: 'Session needs repair',
  projection_stale: 'Session needs repair',
};
// What stands in the way of a session or the list. A token that is no longer good may only be one
// of an earlier launch: another tab can have the new one.
async function refused(error) {
  const current = generation;
  if (error.code === 'unauthorized') {
    await stop();
    if (await launch.renew()) { if (current + 1 === generation) await route(); return; }
    if (current + 1 !== generation) return;
    notice('No access', 'This page has no valid launch token. Open a session from a tab that still works, or run `bcode web` again.');
    return;
  }
  await stop();
  if (current + 1 !== generation) return;
  notice(REFUSALS[error.code] ?? 'Session unavailable', error.detail || 'The session could not be opened.');
}
const backendError = error => {
  for (let at = error; at; at = at.cause) if (at instanceof BackendError) return at;
  return undefined;
};

const initialized = init({ module_or_path: new URL('./bcode_tui_web_bg.wasm', import.meta.url) });
initialized.catch(() => { /* each session that needs it says so */ });
async function stop() {
  generation++;
  lifetime?.abort();
  const previous = host;
  host = undefined;
  list?.dispose();
  list = undefined;
  setControls();
  commitSemanticRegions(semantics, []);
  await previous?.dispose();
}
async function route() {
  await stop();
  const current = generation, session = readAddress();
  element('show-sessions').href = address();
  if (!await launch.obtain()) {
    if (current === generation) await refused(new BackendError({ error: 'unauthorized' }));
    return;
  }
  if (current !== generation) return;
  if (session === undefined) startList();
  else await startSession(session);
}
function startList() {
  show('list', 'Sessions');
  status.textContent = '';
  const controller = new AbortController();
  lifetime = controller;
  let base;
  try { base = backendBase(backendOrigin, window.location, allowedBackendOrigins); }
  catch { notice('No access', 'This page may not use the backend that its address names.'); return; }
  list = mountSessionList({
    root: element('sessions'), href: address, open: session => { location.hash = address(session); },
    request: (path, body) => postJson({ base, path, body, token: launch.token, signal: controller.signal }),
    onRows: rows => { for (const row of rows) titles.set(row.id, row.title); },
    onError: error => {
      if (error?.code !== 'unauthorized') return false;
      void refused(error);
      return true;
    },
  });
  list.focus();
}
async function startSession(sessionId) {
  const current = ++generation;
  const previous = mounting;
  show('session', titles.get(sessionId) ?? 'Session');
  status.textContent = 'Opening the session…';
  const controller = new AbortController();
  lifetime = controller;
  lastState = {};
  const recoveryState = recoveryStates.get(sessionId) ?? {};
  recoveryStates.set(sessionId, recoveryState);
  try {
    // A second session, or a restored bfcache page, must not create a second retained compositor
    // while the old mount/presentation is settling.
    await previous?.then(next => next.dispose()).catch(() => {});
    await initialized;
    if (current !== generation || controller.signal.aborted) return;
    const platform = createBrowserPlatformPorts({
      root: element('platform-dialogs'), signal: controller.signal,
      onError: message => { if (current === generation) status.textContent = message; },
    });
    mounting = mountBrowserSession({
      wasm, mountInteractiveSurface,
      container: element('surface'), canvas: element('bcode-canvas'),
      sessionId, token: launch.token, backendOrigin, allowedBackendOrigins, recoveryState, signal: controller.signal,
      capabilities: { ...platform, ...globalThis.bcodeTuiConfig?.capabilities, dispose: () => platform.dispose() },
      onState: state => {
        if (current !== generation) return;
        lastState = state;
        setControls(state);
        if (state.unresolvedSubmission) status.textContent = 'Unresolved submission retained. Retry sends the same identity; no automatic replay.';
        else if (state.controlUncertain) status.textContent = 'Control outcome unknown. Refresh and explicitly acknowledge before another decision.';
        else if (host) status.textContent = 'Browser BMUX session connected';
      },
      onSemantics: regions => { if (current === generation) commitSemanticRegions(semantics, regions); },
      onError: message => { if (current === generation) status.textContent = message; },
      onRefused: error => { if (current === generation && host) void refused(error); },
    });
    const next = await mounting;
    if (current !== generation || controller.signal.aborted) await next.dispose();
    else {
      host = next;
      status.textContent = 'Browser BMUX session connected';
      setControls(lastState);
      if (lastState.unresolvedSubmission) status.textContent = 'Unresolved submission retained. Review before exact retry.';
      host.focus();
    }
  } catch (error) {
    controller.abort();
    if (current !== generation) return;
    const reason = backendError(error);
    if (reason) await refused(reason);
    else notice('Session unavailable', 'The session view could not be started. A draft of this page is kept.');
  }
}
window.addEventListener('hashchange', () => { void route(); });
window.addEventListener('pagehide', () => { void stop().catch(() => {}); });
window.addEventListener('pageshow', event => { if (event.persisted) void route(); });
await route();
