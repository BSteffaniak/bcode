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
const toolbar = element('session-toolbar');
const modelSelect = element('toolbar-model');
const modelReason = element('toolbar-model-reason');
const agentSelect = element('toolbar-agent');
const agentReason = element('toolbar-agent-reason');
const effortSelect = element('toolbar-effort');
const effortReason = element('toolbar-effort-reason');
const renameButton = element('toolbar-rename');
const compactButton = element('toolbar-compact');
const compactReason = element('toolbar-compact-reason');
const renameDialog = element('rename-dialog');
const renameForm = element('rename-form');
const renameInput = element('rename-input');
const slashConfirmBar = element('slash-confirm-bar');
const slashConfirmText = element('slash-confirm-text');
let currentControls = null;
let currentTitle = '';
let modelChoicesByKey = new Map();
// The view that is shown: the list, one session, or why there is neither.
function show(view, title) {
  for (const [id, name] of [['sessions', 'list'], ['surface', 'session'], ['notice', 'notice']]) element(id).hidden = name !== view;
  element('session-controls').hidden = view === 'list';
  toolbar.hidden = view !== 'session' || !currentControls;
  if (view !== 'session') slashConfirmBar.hidden = true;
  refresh.hidden = view !== 'session';
  document.title = `${title} · Bcode`;
}
function modelChoiceKey(choice) {
  return `${choice.provider_plugin_id}\u001f${choice.model_id}\u001f${choice.account_reference ?? ''}\u001f${choice.external_auth_binding ?? ''}`;
}
function modelChoiceLabel(choice) {
  const provider = choice.provider_name || choice.provider_plugin_id;
  const name = !choice.display_name || choice.display_name === choice.model_id
    ? choice.model_id : `${choice.display_name} (${choice.model_id})`;
  let label = `${provider} / ${name}`;
  if (choice.account_reference) label += ` [${choice.account_reference}]`;
  if (choice.available === false && choice.unavailable_reason) label += ` — ${choice.unavailable_reason}`;
  return label;
}
function setReason(node, reason) {
  node.textContent = reason ?? '';
  node.hidden = !reason;
}
function renderToolbar(payload) {
  currentControls = payload?.controls ?? null;
  currentTitle = typeof payload?.title === 'string' ? payload.title : '';
  if (!currentControls) {
    toolbar.hidden = true;
    return;
  }
  toolbar.hidden = element('surface').hidden;
  if (currentTitle && shownSession) {
    titles.set(shownSession, currentTitle);
    document.title = `${currentTitle} · Bcode`;
  }
  modelChoicesByKey = new Map();
  modelSelect.replaceChildren();
  const models = Array.isArray(currentControls.models) ? currentControls.models : [];
  for (const choice of models) {
    const key = modelChoiceKey(choice);
    modelChoicesByKey.set(key, choice);
    const option = document.createElement('option');
    option.value = key;
    option.textContent = modelChoiceLabel(choice);
    option.disabled = choice.available === false;
    option.selected = choice.current === true;
    modelSelect.append(option);
  }
  modelSelect.disabled = !host || Boolean(currentControls.model_unavailable_reason) || !models.some(c => c.available !== false);
  const providerIssues = Array.isArray(currentControls.unavailable_providers) && currentControls.unavailable_providers.length > 0
    ? currentControls.unavailable_providers.map(source => `${source.name}: ${source.reason}`).join('; ') : null;
  setReason(modelReason, currentControls.model_unavailable_reason ?? providerIssues);

  agentSelect.replaceChildren();
  const agents = Array.isArray(currentControls.agents) ? currentControls.agents : [];
  for (const choice of agents) {
    const option = document.createElement('option');
    option.value = choice.agent_id;
    option.textContent = choice.unavailable_reason ? `${choice.name} — ${choice.unavailable_reason}`
      : choice.read_only ? `${choice.name} (read-only)` : choice.name;
    option.disabled = choice.available === false;
    option.selected = choice.current === true;
    agentSelect.append(option);
  }
  agentSelect.disabled = !host || Boolean(currentControls.agent_unavailable_reason) || !agents.some(c => c.available !== false);
  setReason(agentReason, currentControls.agent_unavailable_reason);

  effortSelect.replaceChildren();
  const efforts = Array.isArray(currentControls.efforts) ? currentControls.efforts : [];
  for (const choice of efforts) {
    const option = document.createElement('option');
    option.value = choice.value;
    option.textContent = choice.unavailable_reason ? `${choice.value} — ${choice.unavailable_reason}`
      : choice.is_default ? `${choice.value} (default)` : choice.value;
    option.disabled = choice.available === false;
    option.selected = choice.current === true;
    effortSelect.append(option);
  }
  effortSelect.disabled = !host || Boolean(currentControls.effort_unavailable_reason) || !efforts.some(c => c.available !== false);
  setReason(effortReason, currentControls.effort_unavailable_reason);

  renameButton.disabled = !host || currentControls.can_rename !== true;
  renameButton.title = currentControls.rename_unavailable_reason ?? '';
  compactButton.disabled = !host || currentControls.can_compact !== true;
  compactButton.title = currentControls.compact_unavailable_reason ?? '';
  setReason(compactReason, currentControls.compact_unavailable_reason);
}
function openRenameDialog(title = currentTitle) {
  renameInput.value = title;
  if (!renameDialog.open) renameDialog.showModal();
  renameInput.focus();
  renameInput.select();
}
modelSelect.addEventListener('change', () => {
  const choice = modelChoicesByKey.get(modelSelect.value);
  if (!host || !choice || choice.available === false) return;
  const action = {
    type: 'set_model',
    provider_plugin_id: choice.provider_plugin_id,
    model_id: choice.model_id,
    ...(choice.account_reference ? { account_reference: choice.account_reference } : {}),
    ...(choice.external_auth_binding ? { external_auth_binding: choice.external_auth_binding } : {}),
  };
  runExplicit(() => host.control(JSON.stringify(action)));
});
agentSelect.addEventListener('change', () => {
  if (!host || !agentSelect.value) return;
  runExplicit(() => host.control(JSON.stringify({ type: 'set_agent', agent_id: agentSelect.value })));
});
effortSelect.addEventListener('change', () => {
  if (!host || !effortSelect.value) return;
  runExplicit(() => host.control(JSON.stringify({ type: 'set_reasoning', effort: effortSelect.value })));
});
compactButton.addEventListener('click', () => {
  if (!host) return;
  runExplicit(() => host.control(JSON.stringify({ type: 'compact_context' })));
});
renameButton.addEventListener('click', () => {
  if (!host) return;
  openRenameDialog();
});
element('rename-cancel').addEventListener('click', () => {
  if (renameDialog.open) renameDialog.close();
  host?.focus();
});
renameForm.addEventListener('submit', event => {
  event.preventDefault();
  if (renameDialog.open) renameDialog.close();
  if (!host) return;
  const trimmed = renameInput.value.trim();
  runExplicit(() => host.control(JSON.stringify({ type: 'rename_session', name: trimmed || null })));
});
element('slash-confirm-send').addEventListener('click', () => {
  slashConfirmBar.hidden = true;
  if (host) runExplicit(() => host.confirmSlashSubmission());
});
element('slash-confirm-cancel').addEventListener('click', () => {
  slashConfirmBar.hidden = true;
  if (host) runExplicit(() => host.dismissSlashConfirmation());
});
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
// How long a message on its way may hold up the next view.
const SETTLE_MS = 5000;
let host, mounting, lifetime, list;
// The session of `host`.
let shownSession;
// The session that is being left, and the end of that.
let departing, departed = Promise.resolve();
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
// A message on its way has no time to arrive here, but the reader hears of it.
async function refused(error) {
  const current = generation;
  if (error.code === 'unauthorized') {
    await stop(1);
    if (await launch.renew()) { if (current + 1 === generation) await route(); return; }
    if (current + 1 !== generation) return;
    notice('No access', 'This page has no valid launch token. Open a session from a tab that still works, or run `bcode web` again.');
    return;
  }
  await stop(1);
  if (current + 1 !== generation) return;
  notice(REFUSALS[error.code] ?? 'Session unavailable', error.detail || 'The session could not be opened.');
}
const backendError = error => {
  for (let at = error; at; at = at.cause) if (at instanceof BackendError) return at;
  return undefined;
};

const initialized = init({ module_or_path: new URL('./bcode_tui_web_bg.wasm', import.meta.url) });
initialized.catch(() => { /* each session that needs it says so */ });
// Ends the view that is shown. A message that the reader just sent gets up to `settleMs` to arrive.
async function stop(settleMs = SETTLE_MS) {
  generation++;
  const previous = host, ending = lifetime;
  host = lifetime = undefined;
  list?.dispose();
  list = undefined;
  currentControls = null;
  currentTitle = '';
  toolbar.hidden = true;
  slashConfirmBar.hidden = true;
  if (renameDialog.open) renameDialog.close();
  setControls();
  commitSemanticRegions(semantics, []);
  if (previous) {
    departing = previous;
    departed = leave(previous, settleMs, shownSession).catch(() => { /* what failed is gone all the same */ }).finally(() => {
      ending?.abort();
      if (departing === previous) departing = undefined;
    });
  } else ending?.abort();
  // Another change of the view meanwhile waits for the same end.
  await departed;
}
const LEFT_MESSAGE = {
  returned: 'was not sent. Open that session to change it.',
  unkept: 'was not sent. Open that session to see it.',
  unresolved: 'may not have been sent. Open that session to retry it.',
};
// The session that `left-message` is about.
let toldSession;
// What the reader has to know of a message in the session that they left.
function tellLeft(sessionId, outcome) {
  if (!LEFT_MESSAGE[outcome]) return;
  const title = titles.get(sessionId);
  element('left-message').textContent = `A message in ${title ? `“${title}”` : 'the session that you left'} ${LEFT_MESSAGE[outcome]}`;
  toldSession = sessionId;
}
function clearLeft() {
  element('left-message').textContent = '';
  toldSession = undefined;
}
async function leave(session, settleMs, sessionId) {
  // The next view has the address already, so nothing more is typed into this one.
  const surface = element('surface');
  surface.inert = true;
  const slow = setTimeout(() => { status.textContent = 'Sending your message…'; }, 300);
  try { if (settleMs > 0) tellLeft(sessionId, await session.settle(settleMs)); }
  finally {
    clearTimeout(slow);
    try { await session.dispose(); }
    finally { surface.inert = false; }
  }
}
async function route() {
  const current = generation + 1;
  await stop();
  if (current !== generation) return;
  const session = readAddress();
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
      onControls: payload => { if (current === generation) renderToolbar(payload); },
      onSlashConfirm: ({ command, text }) => {
        if (current !== generation) return;
        slashConfirmText.textContent = `${command} is not a recognized command. Send "${text.slice(0, 120)}" as a normal message?`;
        slashConfirmBar.hidden = false;
      },
      onOpenRename: ({ currentTitle: title }) => {
        if (current === generation) openRenameDialog(title);
      },
      onStatus: message => { if (current === generation) status.textContent = message; },
      onError: message => { if (current === generation) status.textContent = message; },
      onRefused: error => { if (current === generation && host) void refused(error); },
    });
    const next = await mounting;
    if (current !== generation || controller.signal.aborted) await next.dispose();
    else {
      host = next;
      shownSession = sessionId;
      // The session itself shows what became of its message.
      if (toldSession === sessionId) clearLeft();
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
window.addEventListener('hashchange', () => {
  // It was there for the view before. The session that is left now may bring one of its own.
  clearLeft();
  void route();
});
window.addEventListener('pagehide', () => {
  void stop(0).catch(() => {});
  void departing?.dispose().catch(() => {});
});
window.addEventListener('pageshow', event => { if (event.persisted) void route(); });
await route();
