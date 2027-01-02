import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
// Source module has no Node/package dependencies; packaging selects its module URL.
const source = await readFile(new URL('../src/browser-session.js', import.meta.url), 'utf8');
const { readBounded, backendBase, mountBrowserSession, commitSemanticRegions, decodeArtifactImage, createBrowserPlatformPorts } = await import(`data:text/javascript;base64,${Buffer.from(source).toString('base64')}`);

function response(chunks, headers = {}) {
  let cancelled = false;
  return {
    ok: true, headers: new Headers(headers),
    body: { cancel: async () => { cancelled = true; }, getReader: () => ({
      async read() { return chunks.length ? { value: chunks.shift(), done: false } : { done: true }; },
      async cancel() { cancelled = true; }, releaseLock() {},
    }) },
    get cancelled() { return cancelled; },
  };
}
const jsonResponse = value => response([new TextEncoder().encode(JSON.stringify(value))]);
const tick = () => new Promise(resolve => setImmediate(resolve));
// Input and what it starts run outside the refresh: let them finish.
const settle = async (ticks = 30) => { for (let index = 0; index < ticks; index++) await tick(); };
const SESSION = '00000000-0000-4000-8000-000000000001';
const ID = '00000000-0000-4000-8000-000000000002';

// Host contract double only: native semantic validation and real Canvas/browser
// behavior require their owning native tests and packaged browser smoke harness.
async function fixture({ fetch, recoveryState = {}, timeout = 1000, fault, signal, capabilities = {}, intents = [], visualReferences, acceptVisual, feed, document, policyRevision, pages, context = { value: 'composer' }, selection = {}, enterSubmits = false, pollMs = 60000, onRefused } = {}) {
  const calls = [], errors = [], results = [], accessibility = [], instances = [], bodies = [], states = [], semantics = [];
  let callbacks;
  class BrowserSession {
    constructor() { this.contexts = []; this.draft = ''; this.pending = null; this.epoch = null; this.active = false; this.freed = false; instances.push(this); }
    check() { assert.equal(this.active, false); assert.equal(this.freed, false); }
    configure_bindings() { this.check(); if (fault === 'configure') throw new Error('configure failed'); }
    take_clipboard() { this.check(); return null; }
    resize() { this.check(); calls.push('resize'); }
    accept_snapshot(json) {
      this.check(); const { epoch } = JSON.parse(json);
      if (this.epoch !== null && this.epoch !== epoch) throw 'server epoch changed; remount required';
      this.epoch = epoch; calls.push(`accept:${epoch}`);
    }
    next_visual_artifact(now) {
      this.check(); assert.equal(typeof now, 'bigint');
      const reference = visualReferences?.shift();
      if (!reference) return null;
      const claim = String(calls.filter(value => value === 'visual-claim').length + 1);
      calls.push('visual-claim'); this.visualClaim = reference.lease?.claim ?? claim;
      if (reference.lease) return JSON.stringify({ claim, ...reference.lease });
      if (reference.length < 1 || reference.length > 65536) throw new Error('native visual range rejected');
      return JSON.stringify({ claim, request_json: this.prepare_artifact(reference.item_id, reference.reference_key, BigInt(reference.offset), reference.length) });
    }
    fail_visual_artifact(claim, now) {
      this.check(); assert.equal(typeof now, 'bigint'); assert.equal(claim, this.visualClaim);
      calls.push('visual-fail'); this.visualClaim = null;
    }
    accept_visual_artifact_claim(claim, json, now) {
      this.check(); assert.equal(typeof now, 'bigint'); assert.equal(claim, this.visualClaim);
      calls.push('visual-accept');
      const result = acceptVisual ? acceptVisual(json, claim, now) : true;
      this.visualClaim = null;
      return result;
    }
    prepare_image() { this.check(); return true; }
    accept_image(bytes, width, height) { this.check(); calls.push('image'); return bytes.length === width * height * 4; }
    prepare_artifact(item, reference, offset, length) { this.check(); return `{"session_id":"${SESSION}","epoch":"${ID}","revision":18446744073709551615,"observation":${JSON.stringify(this.epoch)},"item_id":${JSON.stringify(item)},"reference_key":${JSON.stringify(reference)},"offset":${offset},"length":${length}}`; }
    accept_history(json, direction) { this.check(); calls.push(`history:${direction}`); this.accept_snapshot(json); }
    input(json, context) {
      this.check(); const event = JSON.parse(json); calls.push(`input:${event.type ?? 'test'}`); this.contexts.push(context);
      if (event.type === 'text' || event.type === 'paste') this.draft += event.text;
      else if (event.text) this.draft = event.text;
      return event.submit === true || event.key === 'Enter' && enterSubmits && this.draft.trim() !== '';
    }
    delete_selection(context) { this.check(); assert.equal(context, 'composer'); calls.push('cut'); }
    input_context() { this.check(); return context.value; }
    captures_key(json) { this.check(); const key = JSON.parse(json); return key.ctrl === true && key.key === 'k'; }
    selection() { this.check(); return selection.value == null ? undefined : JSON.stringify(selection.value); }
    detach_draft() { this.check(); this.detached = this.draft; this.draft = ''; }
    restore_draft() { this.check(); if (this.draft === '') this.draft = this.detached ?? ''; this.detached = undefined; }
    async present() { this.check(); this.active = true; await tick(); this.active = false; calls.push('present'); return fault !== 'uncommitted'; }
    retry_submission() { this.check(); return this.pending; }
    prepare_submission(identity) { this.check(); assert.notEqual(this.draft.trim(), '', 'message must not be empty'); this.pending = JSON.stringify({ session_id: SESSION, submission_id: identity, text: this.draft, placement: 'steering' }); return this.pending; }
    submission_needs_preparation() { this.check(); return capabilities.managedPreparation === true && !JSON.parse(this.pending).prepared; }
    accept_submission_preparation(json) {
      this.check(); const response = JSON.parse(json);
      if (response.outcome?.type === 'too_long') {
        // What Rust does with a message whose preparation exceeds the request limit.
        this.pending = null; this.draft = [this.detached, this.draft].filter(Boolean).join('\n\n'); this.detached = undefined;
        intents.push({ type: 'unavailable', message: 'too long' });
        return false;
      }
      if (response.outcome?.type !== 'submission_prepared') throw new Error('invalid preparation');
      const pending = JSON.parse(this.pending);
      pending.managed = response.outcome.managed; pending.prepared = true;
      this.pending = JSON.stringify(pending); calls.push('native-prepared');
      return true;
    }
    refuse_submission_preparation(code) {
      this.check();
      if (code !== 'native_backend_unavailable') return false;
      this.pending = null; this.draft = [this.detached, this.draft].filter(Boolean).join('\n\n'); this.detached = undefined;
      intents.push({ type: 'unavailable', message: 'no native backend' });
      return true;
    }
    admit_submission() { this.check(); return this.draft.trim() !== ''; }
    settle_submission(json) {
      this.check(); const receipt = JSON.parse(json);
      if (receipt.refused) {
        this.pending = null; this.draft = [this.detached, this.draft].filter(Boolean).join('\n\n'); this.detached = undefined;
        intents.push({ type: 'unavailable', message: 'not taken' });
        return false;
      }
      if (receipt.submission_id !== JSON.parse(this.pending).submission_id) throw new Error('unmatched receipt');
      if (this.draft === JSON.parse(this.pending).text) this.draft = '';
      this.detached = undefined;
      this.pending = null; calls.push('settled');
      return true;
    }
    take_intents() { this.check(); return JSON.stringify(intents.splice(0, 16)); }
    accessibility() { this.check(); return JSON.stringify({ label: 'Committed session', description: 'Load older history. New messages below' }); }
    prepare_history(direction) {
      this.check();
      return `{"session_id":"${SESSION}","epoch":"${ID}","revision":18446744073709551615,"direction":"${direction}"}`;
    }
    prepare_control(json) {
      this.check(); const action = JSON.parse(json);
      if (!['permission', 'permission_batch', 'interaction'].includes(action.type)) throw new Error('invalid browser control');
      return `{"session_id":"${SESSION}","epoch":"${ID}","revision":18446744073709551615,"action":${json}}`;
    }
    accept_control(actionJson, json) {
      this.check(); const action = JSON.parse(actionJson); const value = JSON.parse(json);
      const allowed = { permission: ['permission_resolved'], permission_batch: ['permission_batch_resolved'], interaction: ['none', 'interaction_resolved'] };
      if (value.schema_version !== 1 || !allowed[action.type]?.includes(value.outcome?.type)) throw new Error('invalid control response');
      calls.push('control-accepted');
    }
    export_recovery() {
      this.check();
      // Same envelope shape as SessionSurface/WASM; editor buffer is owned by Rust.
      return JSON.stringify({ schema_version: 1, editor: { text: this.draft || this.detached || '' }, submission: JSON.stringify({ schema_version: 1, session: SESSION, pending: this.pending === null ? null : JSON.parse(this.pending) }) });
    }
    restore_recovery(json) {
      this.check(); const state = JSON.parse(json); assert.equal(state.schema_version, 1);
      this.draft = state.editor.text;
      const submission = JSON.parse(state.submission); assert.equal(submission.session, SESSION);
      this.pending = submission.pending === null ? null : JSON.stringify(submission.pending);
      calls.push('restored');
    }
    cancel_pointer() { this.check(); calls.push('cancel'); }
    dispose() { this.check(); calls.push('dispose'); }
    free() { this.check(); this.freed = true; calls.push('free'); }
  }
  if (feed) {
    // Transcript feed ABI: Rust claims history reads, owns the live cursor and deadlines.
    Object.assign(BrowserSession.prototype, {
      next_host_request() { this.check(); const claim = feed.claims.shift(); return claim === undefined ? null : JSON.stringify(claim); },
      accept_history_page(claim, json) { this.check(); calls.push(`page:${claim}`); feed.pages.push({ claim, json }); return true; },
      fail_history_page(claim) { this.check(); calls.push(`page-failed:${claim}`); },
      live_request() { this.check(); return JSON.stringify({ session_id: SESSION, ...(this.cursor ? { cursor: this.cursor } : {}) }); },
      accept_live(json) { this.check(); const batch = JSON.parse(json); this.cursor = batch.cursor; calls.push(`live:${batch.continuity}`); return true; },
      next_deadline() { this.check(); return feed.deadline ?? null; },
      advance() { this.check(); feed.deadline = null; calls.push('advance'); return true; },
    });
  }
  if (pages) {
    // Page frame ABI: Rust names library ranges and verifies them; the document waits for them.
    Object.assign(BrowserSession.prototype, {
      page_overlays() { this.check(); return JSON.stringify(pages.overlays); },
      page_document(key, source) { this.check(); calls.push(`document:${key}`); return pages.document(key, source); },
      page_library_request(key, source) { this.check(); const next = pages.requests.shift(); return next === undefined ? null : next; },
      accept_page_library(key, source, json) { this.check(); calls.push(`library:${key}`); pages.accepted.push(json); },
      page_stream_html(key, source) { this.check(); calls.push(`stream:${source}`); return pages.streamHtml ? pages.streamHtml(key, source) : null; },
      accept_page_rows(key, source, rows) { this.check(); calls.push(`rows:${key}:${rows}`); return false; },
      page_message(key, source, payload) { this.check(); return `[page ${key} sent]\n${JSON.parse(payload)}`; },
      fill_composer(text) { this.check(); if (this.draft !== '') return false; this.draft = text; return true; },
    });
  }
  const listeners = {};
  const window = { performance: { now: () => 1234.9 }, location: { origin: 'https://ui.example' }, crypto: { randomUUID: () => ID }, setTimeout, clearTimeout,
    ...(pages ? { addEventListener(type, callback) { listeners[type] = callback; } } : {}) };
  if (policyRevision !== undefined) BrowserSession.prototype.policy_revision = function () { this.check(); return policyRevision; };
  const canvas = { id: 'canvas' }, container = { ownerDocument: Object.assign(document ?? {}, { defaultView: window }), append() {},
    addEventListener(type, callback) { listeners[type] = callback; }, after(panel) { pages?.panels?.push(panel); } };
  const mounting = mountBrowserSession({
    wasm: { BrowserSession }, container, canvas, sessionId: SESSION, token: 'private-launch', recoveryState,
    requestTimeoutMs: timeout, pollMs, onRefused, signal, capabilities, onError: message => errors.push(message), onBackendResult: result => results.push(result),
    onState: state => states.push(state), onSemantics: regions => semantics.push(regions),
    mountInteractiveSurface(options) { callbacks = options; options.onResize({ width: 90, height: 90, device_pixel_ratio: 1 }); return { setAccessibility(value) { accessibility.push(value); }, dispose() { calls.push('bridge-dispose'); }, focus() {} }; },
    async fetch(url, options) {
      assert.equal(url.origin, 'https://ui.example'); assert.equal(options.cache, 'no-store');
      assert.equal(options.redirect, 'error'); assert.equal(options.credentials, 'omit');
      assert.equal(options.referrerPolicy, 'no-referrer');
      if (options.body) bodies.push(options.body);
      return fetch ? fetch(url, options) : jsonResponse(options.body ? { submission_id: ID } : { epoch: 'first' });
    },
  });
  return { mounting, calls, errors, results, accessibility, instances, bodies, states, semantics, recoveryState, listeners, window, get callbacks() { return callbacks; } };
}

test('refresh stages semantics without erasing committed targets and fences pending input', async t => {
  const f = await fixture(); const host = await f.mounting;
  t.after(() => host.dispose());
  const session = f.instances[0];
  const regions = [{ id: 'question-0.option-1', disabled: false,
    area: { x: 0, y: 0, width: 4, height: 1 } }];
  session.accessibility = () => JSON.stringify({ label: 'Question', description: '', regions });
  await host.refresh();
  const publications = f.semantics.length;
  let release, entered;
  const pending = new Promise(resolve => { release = resolve; });
  const started = new Promise(resolve => { entered = resolve; });
  session.present = async () => { entered(); await pending; return true; };
  const refreshing = host.refresh();
  await started;
  assert.equal(f.semantics.length, publications);
  assert.deepEqual(f.semantics.at(-1), regions);
  assert.equal(f.callbacks.mapPoint({ x: 1, y: 1 }), null);
  release(); await refreshing;
  assert.deepEqual(f.semantics.at(-1), regions);
  assert.notEqual(f.callbacks.mapPoint({ x: 1, y: 1 }), null);
  session.present = async () => false;
  await host.refresh();
  assert.deepEqual(f.semantics.at(-1), []);
  assert.equal(f.callbacks.mapPoint({ x: 1, y: 1 }), null);
  session.present = async () => true;
  await host.refresh();
  session.present = async () => { throw new Error('output failed'); };
  await assert.rejects(host.refresh(), /output failed/);
  assert.deepEqual(f.semantics.at(-1), []);
  assert.equal(f.callbacks.mapPoint({ x: 1, y: 1 }), null);
});

test('streamed byte budget and invalid UTF-8 fail closed', async () => {
  const r = response([new Uint8Array(3), new Uint8Array(3)]);
  await assert.rejects(readBounded(r, 5), /too large/);
  assert.equal(r.cancelled, true);
  await assert.rejects(readBounded(response([new Uint8Array([255])]), 100));
  await assert.rejects(readBounded(response([], { 'content-length': '999' }), 5), /too large/);
});

test('UTF-8 spans chunks and preserves exact u64 JSON', async () => {
  const text = '{"revision":18446744073709551615,"text":"🦀"}';
  assert.equal(await readBounded(response([...new TextEncoder().encode(text)].map(b => new Uint8Array([b]))), 1024), text);
});

test('aborting a stalled stream does not wait for its read or cancel', async () => {
  const controller = new AbortController();
  let cancelled = false;
  const r = { ok: true, headers: new Headers(), body: { getReader: () => ({ read: () => new Promise(() => {}), cancel() { cancelled = true; return new Promise(() => {}); }, releaseLock() {} }) } };
  const reading = readBounded(r, 100, controller.signal);
  controller.abort();
  await assert.rejects(reading, /aborted/); assert.equal(cancelled, true);
});

test('backend origins require explicit consent and secure transport', () => {
  const location = { origin: 'https://ui.example' };
  assert.equal(backendBase(undefined, location).origin, location.origin);
  assert.throws(() => backendBase('https://api.example', location));
  assert.equal(backendBase('https://api.example', location, ['https://api.example']).origin, 'https://api.example');
  for (const origin of ['https://user:pass@ui.example', 'https://ui.example/path', 'http://remote.example', 'file:///']) assert.throws(() => backendBase(origin, location));
});

test('the bridge captures only the combinations that Rust has a command for', async () => {
  const f = await fixture();
  const host = await f.mounting;
  const capture = f.callbacks.isCapturedKey;
  assert.equal(capture({ key: 'k', ctrlKey: true }), true);
  assert.equal(capture({ key: 'v', ctrlKey: true }), false);
  assert.equal(capture({ key: 'r', metaKey: true }), false);
  assert.equal(capture({ key: 'x'.repeat(65), ctrlKey: true }), false);
  await host.dispose();
  assert.equal(capture({ key: 'k', ctrlKey: true }), false);
});

test('ambiguous retries use exact payload and only matched receipt clears draft', async () => {
  let attempts = 0;
  const f = await fixture({ fetch: async (_, options) => {
    if (!options.body) return jsonResponse({ epoch: 'first' });
    attempts++;
    if (attempts === 1) throw new Error('private transport details');
    return jsonResponse({ submission_id: attempts === 2 ? 'wrong' : ID });
  } });
  const host = await f.mounting;
  f.callbacks.onInput({ text: 'draft 🦀', submit: true });
  await settle(); await host.refresh();
  await assert.rejects(host.retrySubmission(), /unmatched/);
  await host.retrySubmission();
  assert.equal(new Set(f.bodies).size, 1); assert.equal(f.bodies.length, 3);
  assert.equal(f.instances[0].draft, '');
  assert.ok(f.errors.length > 0); assert.ok(f.errors.every(message => !message.includes('private transport')));
  await assert.rejects(host.retrySubmission(), /no unresolved/);
  await host.dispose(); await host.dispose();
  assert.equal(f.calls.filter(call => call === 'free').length, 1);
});

test('epoch remount preserves draft and unresolved submission with a fresh observation', async () => {
  let epoch = 'first';
  const f = await fixture({ fetch: async (_, options) => options.body ? Promise.reject(new Error('ambiguous')) : jsonResponse({ epoch }) });
  const host = await f.mounting;
  f.callbacks.onInput({ text: 'original', submit: true }); await settle(); await host.refresh();
  const exact = f.instances[0].pending;
  f.callbacks.onInput({ text: 'newer draft' }); await settle(); await host.refresh();
  epoch = 'restarted'; await host.refresh();
  assert.equal(f.instances.length, 2); assert.equal(f.instances[0].freed, true);
  assert.equal(f.instances[1].draft, 'newer draft'); assert.equal(f.instances[1].pending, exact);
  assert.equal(f.instances[1].epoch, 'restarted');
  await host.dispose();
  const next = await fixture({ recoveryState: f.recoveryState });
  const remounted = await next.mounting;
  assert.equal(next.instances[0].draft, 'newer draft'); assert.equal(next.instances[0].pending, exact);
  await remounted.dispose();
});

test('managed preparation is retained before dispatch and ambiguous retry never prepares a new target', async () => {
  let prepares = 0, sends = 0;
  const nativeBodies = [];
  const f = await fixture({ capabilities: { managedPreparation: true }, fetch: async (url, options) => {
    if (!options.body) return jsonResponse({ epoch: 'first' });
    if (url.pathname.endsWith('/prepare-submission')) {
      prepares++;
      return jsonResponse({ schema_version: 1, outcome: { type: 'submission_prepared', managed: { captured: 'generation-3-attempt-1' } } });
    }
    sends++; nativeBodies.push(options.body);
    return jsonResponse({ schema_version: 1, error: 'submission_outcome_unknown' });
  } });
  const host = await f.mounting;
  f.callbacks.onInput({ text: 'native input', submit: true });
  await settle(); await host.refresh();
  assert.equal(prepares, 1); assert.equal(sends, 1);
  assert.equal(JSON.parse(f.instances[0].pending).managed.captured, 'generation-3-attempt-1');
  assert.ok(f.recoveryState.value.includes('generation-3-attempt-1'));
  await host.retrySubmission().catch(() => {});
  assert.equal(prepares, 1); assert.equal(sends, 2);
  assert.equal(nativeBodies[0], nativeBodies[1]);
  await host.dispose();
});

test('deadlines release stalled fetches and visible errors retain pending submission', async () => {
  const f = await fixture({ timeout: 10, fetch: async (_, options) => options.body ? new Promise(() => {}) : jsonResponse({ epoch: 'first' }) });
  const host = await f.mounting;
  f.callbacks.onInput({ text: 'draft', submit: true });
  await settle(); await host.refresh();
  assert.ok(f.instances[0].pending); assert.ok(f.errors.length > 0);
  await host.dispose();
});

test('disposal aborts transport, ignores late results and rejects stale bridge callbacks', async () => {
  let release, blocked = false;
  const f = await fixture({ fetch: async () => blocked ? new Promise(resolve => { release = resolve; }) : jsonResponse({ epoch: 'first' }) });
  const host = await f.mounting;
  blocked = true;
  const refresh = host.refresh(); await tick();
  const count = f.calls.filter(call => call.startsWith('accept')).length;
  await host.dispose(); await refresh.catch(() => {});
  release(jsonResponse({ epoch: 'late' })); await tick();
  f.callbacks.onInput({ text: 'stale' }); f.callbacks.onResize({ width: 100, height: 100, device_pixel_ratio: 1 });
  assert.equal(f.callbacks.mapPoint({ x: 1, y: 1 }), null);
  assert.equal(f.calls.filter(call => call.startsWith('accept')).length, count);
  assert.equal(f.instances[0].freed, true);
});

test('bounded callback queue reports overflow and coalesces resize', async () => {
  const f = await fixture(); const host = await f.mounting;
  for (let i = 0; i < 1000; i++) {
    f.callbacks.onInput({ text: `${i}` });
    f.callbacks.onResize({ width: 90 + i, height: 90, device_pixel_ratio: 1 });
  }
  await tick(); await host.dispose();
  assert.ok(f.errors.length > 0);
  assert.ok(f.calls.filter(call => call === 'present').length < 70);
});

test('queued pointer coordinates cannot target a newer committed output', async () => {
  const f = await fixture(); const host = await f.mounting;
  assert.ok(f.callbacks.mapPoint({ x: 1, y: 1 }));
  f.callbacks.onInput({ type: 'text', text: 'changes output' });
  f.callbacks.onInput({ type: 'pointer', action: 'down', x: 1, y: 1 });
  await settle(); await host.refresh();
  assert.equal(f.calls.includes('input:pointer'), false);
  assert.ok(f.calls.includes('cancel'));
  await host.dispose();
});

test('external lifetime abort cancels an initializing mount', async () => {
  const controller = new AbortController();
  const f = await fixture({ signal: controller.signal, fetch: () => new Promise(() => {}) });
  await tick(); controller.abort();
  await assert.rejects(f.mounting, /initialization failed/);
  assert.equal(f.instances[0].freed, true);
});

test('backend JSON error envelopes are visible without clearing recovery', async () => {
  const f = await fixture({ fetch: async (_, options) => jsonResponse(options.body ? { schema_version: 1, error: 'submission_outcome_unknown' } : { epoch: 'first' }) });
  const host = await f.mounting;
  f.callbacks.onInput({ text: 'retain me', submit: true }); await settle(); await host.refresh();
  assert.ok(f.errors.length > 0); assert.ok(f.instances[0].pending);
  await host.dispose();
});

test('chunk work budget bounds streams of empty chunks', async () => {
  await assert.rejects(readBounded(response(Array.from({ length: 32769 }, () => new Uint8Array())), 100), /chunk budget/);
});

test('transcript feed transports Rust history claims verbatim and long-polls live input with its cursor', async () => {
  const claim = (id, cursor) => ({ claim: id, route: '/api/session-view/history-page',
    body: `{"session_id":"${SESSION}","query":{"cursor":${cursor},"limit":512,"direction":"backward"}}` });
  const feed = { claims: [claim('1', 'null'), claim('2', '{"sequence":18446744073709551615}'), claim('3', '{"sequence":7}')], pages: [], deadline: null };
  const historyBodies = [], liveBodies = [], snapshotQueries = [];
  let liveCalls = 0;
  const f = await fixture({ feed, fetch: async (url, options) => {
    if (url.pathname === '/api/session-view/history-page') {
      historyBodies.push(options.body);
      const cursor = JSON.parse(options.body).query.cursor;
      if (cursor === null) return jsonResponse({ schema_version: 1, page: { session_id: SESSION, events: [], has_more: false } });
      if (cursor.sequence === 7) throw new Error('connection reset');
      return jsonResponse({ schema_version: 1, error: 'browser_busy' });
    }
    if (url.pathname === '/api/session-view/live') {
      liveBodies.push(options.body);
      liveCalls++;
      if (liveCalls === 1) return jsonResponse({ schema_version: 1, continuity: 'start', cursor: { epoch: ID, offset: 0 }, events: [], more: false });
      if (liveCalls === 2) return jsonResponse({ schema_version: 1, continuity: 'continuous', cursor: { epoch: ID, offset: 2 }, events: [], more: false });
      // An idle long poll: held open until the session is disposed.
      return new Promise((_, reject) => options.signal.addEventListener('abort', () => reject(new Error('aborted')), { once: true }));
    }
    snapshotQueries.push(url.searchParams.get('transcript'));
    return jsonResponse({ epoch: 'first' });
  } });
  const host = await f.mounting;
  for (let index = 0; index < 50 && (liveCalls < 3 || feed.pages.length < 2 || !f.calls.includes('page-failed:3')); index++) await tick();
  // The snapshot is the variant without transcript items.
  assert.deepEqual(snapshotQueries, ['omit']);
  // Claim bodies are transported verbatim (exact u64 lexemes), answered by claim.
  assert.ok(historyBodies.includes(claim('1', 'null').body));
  assert.ok(historyBodies.includes(claim('2', '{"sequence":18446744073709551615}').body));
  assert.equal(feed.pages[0].claim, '1');
  assert.equal(JSON.parse(feed.pages[0].json).page.session_id, SESSION);
  // Typed error envelopes are answers Rust classifies (retry or degrade); only a failed
  // transport releases the claim. Rust owns every retry.
  const busy = feed.pages.find(page => page.claim === '2');
  assert.equal(JSON.parse(busy.json).error, 'browser_busy');
  assert.ok(!f.calls.includes('page-failed:2'));
  assert.ok(f.calls.includes('page-failed:3'));
  // Two reads at most run at once, leaving connections for submissions and controls.
  assert.ok(historyBodies.length >= 3);
  // Live: subscribe first, then resume from the cursor Rust took from each batch.
  assert.deepEqual(JSON.parse(liveBodies[0]), { session_id: SESSION });
  assert.deepEqual(JSON.parse(liveBodies[1]).cursor, { epoch: ID, offset: 0 });
  assert.deepEqual(JSON.parse(liveBodies[2]).cursor, { epoch: ID, offset: 2 });
  assert.deepEqual(f.calls.filter(call => call.startsWith('live:')), ['live:start', 'live:continuous']);
  const presents = f.calls.filter(call => call === 'present').length;
  await host.dispose();
  for (let index = 0; index < 5; index++) await tick();
  assert.equal(f.calls.filter(call => call === 'present').length, presents, 'nothing after disposal');
});

test('history reads run two at a time, a hidden tab holds no long-poll and snapshots name the installed policy', async () => {
  const claim = id => ({ claim: id, route: '/api/session-view/history-page',
    body: `{"session_id":"${SESSION}","query":{"cursor":{"sequence":${id}},"limit":512,"direction":"backward"}}` });
  const feed = { claims: ['1', '2', '3', '4'].map(claim), pages: [], deadline: null };
  const listeners = new Set();
  const document = { visibilityState: 'hidden',
    addEventListener(type, listener) { assert.equal(type, 'visibilitychange'); listeners.add(listener); },
    removeEventListener(type, listener) { listeners.delete(listener); } };
  const pending = [], snapshotUrls = [];
  let inFlight = 0, peak = 0, liveCalls = 0;
  const f = await fixture({ feed, document, policyRevision: 'policy-7', fetch: async (url, options) => {
    if (url.pathname === '/api/session-view/history-page') {
      inFlight++; peak = Math.max(peak, inFlight);
      await new Promise(resolve => pending.push(resolve));
      inFlight--;
      return jsonResponse({ schema_version: 1, page: { session_id: SESSION, events: [], has_more: false } });
    }
    if (url.pathname === '/api/session-view/live') {
      liveCalls++;
      return new Promise((_, reject) => options.signal.addEventListener('abort', () => reject(new Error('aborted')), { once: true }));
    }
    snapshotUrls.push(url);
    return jsonResponse({ epoch: 'first' });
  } });
  const host = await f.mounting;
  for (let index = 0; index < 20; index++) await tick();
  assert.equal(snapshotUrls[0].searchParams.get('policy'), 'policy-7');
  assert.equal(snapshotUrls[0].searchParams.get('transcript'), 'omit');
  assert.equal(liveCalls, 0, 'a hidden tab does not long-poll');
  assert.equal(inFlight, 2);
  while (feed.pages.length < 4) {
    pending.shift()?.();
    await tick();
  }
  assert.equal(peak, 2);
  document.visibilityState = 'visible';
  for (const listener of [...listeners]) listener();
  for (let index = 0; index < 10 && liveCalls === 0; index++) await tick();
  assert.equal(liveCalls, 1, 'polling resumes when the tab is shown');
  assert.equal(listeners.size, 0);
  await host.dispose();
});

test('engine deadlines drive advance and presentation and stop at disposal', async () => {
  const feed = { claims: [], pages: [], deadline: 5 };
  const f = await fixture({ feed, fetch: async (url, options) => {
    if (url.pathname === '/api/session-view/live') {
      return new Promise((_, reject) => options.signal.addEventListener('abort', () => reject(new Error('aborted')), { once: true }));
    }
    return jsonResponse({ epoch: 'first' });
  } });
  const host = await f.mounting;
  await new Promise(resolve => setTimeout(resolve, 40));
  assert.equal(f.calls.filter(call => call === 'advance').length, 1);
  const index = f.calls.indexOf('advance');
  assert.ok(f.calls.slice(index).includes('present'), 'an advance that changed the transcript presents');
  feed.deadline = 5;
  await host.refresh();
  await host.dispose();
  await new Promise(resolve => setTimeout(resolve, 20));
  assert.equal(f.calls.filter(call => call === 'advance').length, 1, 'no timer survives disposal');
});

test('typed controls validate response and refresh without automatic retry', async () => {
  const attempts = [];
  let reads = 0;
  const f = await fixture({ fetch: async (url, options) => {
    if (url.pathname.endsWith('/control')) {
      attempts.push(options.body);
      if (attempts.length === 1) throw new Error('ambiguous control');
      return jsonResponse({ schema_version: 1, outcome: { type: 'permission_resolved', resolved: true } });
    }
    reads++; return jsonResponse({ epoch: 'first' });
  } });
  const host = await f.mounting;
  await assert.rejects(host.control('{"type":"permission","permission_id":"p","approved":true,"remember":false}'), /outcome may be unknown/);
  assert.equal(attempts.length, 1); assert.equal(reads, 2);
  assert.ok(f.errors.some(message => message.includes('no automatic retry')));
  await assert.rejects(host.control('{"type":"permission","permission_id":"p","approved":false,"remember":false}'), /unresolved/);
  assert.equal(attempts.length, 1);
  await host.acknowledgeControl();
  await host.control('{"type":"permission","permission_id":"p","approved":false,"remember":false}');
  assert.match(attempts[1], /"revision":18446744073709551615/);
  assert.equal(reads, 4); assert.equal(f.results[0].type, 'control');
  await assert.rejects(host.control('{"type":"invoke_skill"}'), /invalid browser control/);
  assert.equal(attempts.length, 2);
  await host.dispose();
});

test('unrelated control outcome fails closed and still refreshes', async () => {
  let reads = 0;
  const f = await fixture({ fetch: async (url) => {
    if (url.pathname.endsWith('/control')) return jsonResponse({ schema_version: 1, outcome: { type: 'submission_accepted' } });
    reads++; return jsonResponse({ epoch: 'first' });
  } });
  const host = await f.mounting;
  await assert.rejects(host.control('{"type":"interaction","interaction_id":"i","input":{"type":"cancel"}}'), /outcome may be unknown/);
  assert.equal(reads, 2); assert.equal(f.results.length, 0);
  assert.equal(f.states.at(-1).controlUncertain, true);
  await assert.rejects(host.control('{"type":"interaction","interaction_id":"i","input":{"type":"cancel"}}'), /Previous control outcome/);
  assert.equal(reads, 2);
  await host.dispose();
});

test('input updates bridge from committed metadata and retired history intents fail closed', async () => {
  const intents = [{ type: 'history', direction: 'older' }];
  const paths = [];
  const f = await fixture({ intents, fetch: async (url) => { paths.push(url.pathname); return jsonResponse({ epoch: 'first' }); } });
  const host = await f.mounting;
  f.callbacks.onInput({ type: 'key' }); await settle(); await host.refresh();
  assert.equal(paths.filter(path => path.includes('/history')).length, 0, 'the engine pages history itself');
  assert.ok(f.errors.length > 0);
  assert.equal(f.accessibility.at(-1).label, 'Committed session');
  assert.match(f.accessibility.at(-1).description, /New messages below/);
  await host.dispose();
});

test('input dispatches safe control intent and never assumes platform capabilities', async () => {
  const intents = [{ type: 'control', action_json: '{"type":"permission","permission_id":"p","approved":false,"remember":false}' }];
  let controls = 0;
  const f = await fixture({ intents, fetch: async (url) => {
    if (url.pathname.endsWith('/control')) { controls++; return jsonResponse({ schema_version: 1, outcome: { type: 'permission_resolved', resolved: true } }); }
    return jsonResponse({ epoch: 'first' });
  } });
  const host = await f.mounting;
  f.callbacks.onInput({ type: 'key' }); await settle(); await host.refresh(); assert.equal(controls, 1);
  intents.push({ type: 'navigate', url: 'https://example.com' });
  f.callbacks.onInput({ type: 'key' }); await settle(); await host.refresh(); assert.ok(f.errors.length);
  await host.dispose();
});

test('navigation and clipboard intents use injected authority and reject unsafe URLs', async () => {
  const opened = [], copied = [], intents = [{ type: 'navigate', url: 'https://example.com/page' }, { type: 'clipboard', text: 'selection' }];
  const f = await fixture({ intents, capabilities: { navigate: url => opened.push(url), writeClipboard: text => copied.push(text) } });
  const host = await f.mounting;
  f.callbacks.onInput({ type: 'key' }); await settle(); await host.refresh();
  assert.deepEqual(opened, ['https://example.com/page']); assert.deepEqual(copied, ['selection']);
  intents.push({ type: 'navigate', url: 'javascript:alert(1)' });
  f.callbacks.onInput({ type: 'key' }); await settle(); await host.refresh();
  assert.equal(opened.length, 1); assert.ok(f.errors.length);
  await host.dispose();
});

test('uncommitted output cannot publish accessibility or enable pointer mapping', async () => {
  const f = await fixture({ fault: 'uncommitted' });
  const host = await f.mounting;
  assert.deepEqual(f.accessibility, [{ label: 'Bcode session', description: '' }]);
  assert.equal(f.callbacks.mapPoint({ x: 1, y: 1 }), null);
  await host.dispose();
});

test('initialization failure releases constructed WASM', async () => {
  const f = await fixture({ fault: 'configure' });
  await assert.rejects(f.mounting, /initialization failed/);
  assert.equal(f.instances[0].freed, true);
});

test('ordinary submit never replays an unresolved operation and recovery exposes explicit retry', async () => {
  let attempts = 0;
  const f = await fixture({ fetch: async (url) => {
    if (url.pathname.endsWith('/submit-message')) { attempts++; throw new Error('ambiguous'); }
    return jsonResponse({ epoch: 'first' });
  } });
  const host = await f.mounting;
  try {
    f.callbacks.onInput({ text: 'retained', submit: true });
    await settle(); await host.refresh();
    assert.equal(attempts, 1);
    assert.equal(f.states.at(-1).unresolvedSubmission, true);
    f.callbacks.onInput({ submit: true });
    await settle(); await host.refresh();
    assert.equal(attempts, 1);
    await assert.rejects(host.retrySubmission());
    assert.equal(attempts, 2);
  } finally { await host.dispose(); }
  assert.deepEqual(f.semantics.at(-1), []);
});

test('unknown control lock survives remount and explicit acknowledgement sends no control', async () => {
  const recoveryState = {};
  const f = await fixture({ recoveryState, fetch: async url => {
    if (url.pathname.endsWith('/control')) throw new Error('unknown');
    return jsonResponse({ epoch: 'first' });
  } });
  const first = await f.mounting;
  await assert.rejects(first.control('{"type":"permission","permission_id":"p","approved":true,"remember":false}'));
  await first.dispose();
  assert.equal(recoveryState.controlUncertain, true);
  const next = await fixture({ recoveryState });
  const host = await next.mounting;
  try {
    await assert.rejects(host.control('{"type":"permission","permission_id":"p","approved":false,"remember":false}'), /unresolved/);
    assert.equal(next.bodies.length, 0);
    await host.acknowledgeControl();
    assert.equal(next.bodies.length, 0);
    assert.equal(next.states.at(-1).controlUncertain, false);
  } finally { await host.dispose(); }
});

test('artifact image admission honors Rust rejection and uses the retained presentation', async t => {
  const originalBitmap = globalThis.createImageBitmap, originalCanvas = globalThis.OffscreenCanvas;
  t.after(() => { globalThis.createImageBitmap = originalBitmap; globalThis.OffscreenCanvas = originalCanvas; });
  let closed = 0;
  globalThis.createImageBitmap = async () => ({ width: 1, height: 1, close() { closed++; } });
  globalThis.OffscreenCanvas = class {
    getContext() { return { drawImage() {}, getImageData() { return { data: new Uint8ClampedArray([255, 0, 0, 255]) }; } }; }
  };
  for (const accepted of [true, false]) {
    const f = await fixture({ fetch: async url => url.pathname.endsWith('/artifact')
      ? jsonResponse({ reference_key: 'image', content_type: 'image/png', bytes: [137], offset: 0, total_bytes: 1 })
      : jsonResponse({ epoch: 'first' }) });
    const host = await f.mounting;
    try {
      const before = f.calls.filter(call => call === 'present').length;
      f.instances[0].accept_image = (bytes, width, height) => {
        assert.deepEqual(Array.from(bytes), [255, 0, 0, 255]);
        assert.equal(width, 1); assert.equal(height, 1);
        return accepted;
      };
      assert.equal(await host.showArtifactImage('item', 'image'), accepted);
      assert.equal(f.calls.filter(call => call === 'present').length, before + Number(accepted));
    } finally { await host.dispose(); }
  }
  assert.equal(closed, 2);
});

test('resize during image decoding rejects the old geometry before Rust admission', async t => {
  const originalBitmap = globalThis.createImageBitmap, originalCanvas = globalThis.OffscreenCanvas;
  t.after(() => { globalThis.createImageBitmap = originalBitmap; globalThis.OffscreenCanvas = originalCanvas; });
  let finishDecode, decoded;
  const started = new Promise(resolve => { decoded = resolve; });
  globalThis.createImageBitmap = () => new Promise(resolve => { finishDecode = resolve; decoded(); });
  let closed = false;
  globalThis.OffscreenCanvas = class {
    getContext() { return { drawImage() {}, getImageData() { return { data: new Uint8ClampedArray([255, 0, 0, 255]) }; } }; }
  };
  const f = await fixture({ fetch: async url => url.pathname.endsWith('/artifact')
    ? jsonResponse({ reference_key: 'image', content_type: 'image/png', bytes: [137], offset: 0, total_bytes: 1 })
    : jsonResponse({ epoch: 'first' }) });
  const host = await f.mounting;
  try {
    const work = host.showArtifactImage('item', 'image');
    await started;
    f.callbacks.onResize({ width: 180, height: 90, device_pixel_ratio: 1 });
    finishDecode({ width: 1, height: 1, close() { closed = true; } });
    assert.equal(await work, false);
    assert.equal(f.calls.includes('image'), false);
    assert.equal(closed, true);
  } finally { await host.dispose(); }
});

test('artifact image decoder accepts bounded raster only and releases resources', async () => {
  let closed = 0;
  const bitmap = { width:2, height:1, close() { closed++; } };
  const environment = {
    async createImageBitmap(blob, options) { assert.equal(blob.type,'image/png'); assert.equal(options.resizeWidth,512); return bitmap; },
    OffscreenCanvas: class { getContext() { return { drawImage() {}, getImageData() { return { data:new Uint8ClampedArray(8) }; } }; } },
  };
  const decoded = await decodeArtifactImage(new Uint8Array([1]), 'image/png', environment);
  assert.equal(decoded.bytes.length,8); assert.equal(closed,1);
  await assert.rejects(decodeArtifactImage(new Uint8Array([1]), 'image/svg+xml', environment), /unavailable/);
  bitmap.width=4096;
  await assert.rejects(decodeArtifactImage(new Uint8Array([1]), 'image/png', environment), /budget/);
  assert.equal(closed,2);
});

/** A fetch whose snapshot answers wait while `slow` is set, and whose submissions wait for `answer`. */
function slowBackend() {
  const waiting = [], submissions = [];
  let revision = 0;
  return {
    slow: false, waiting, submissions,
    release() { this.slow = false; for (const resolve of waiting.splice(0)) resolve(); },
    async fetch(url, options) {
      if (url.pathname.endsWith('/submit-message')) {
        return await new Promise((resolve, reject) => submissions.push({
          body: JSON.parse(options.body), reject,
          answer: () => resolve(jsonResponse({ submission_id: ID })),
        }));
      }
      if (this.slow) await new Promise(resolve => waiting.push(resolve));
      return jsonResponse({ epoch: 'first', revision: ++revision });
    },
  };
}

test('typing, composition and paste are applied in order while a refresh is slow', async () => {
  const backend = slowBackend();
  const f = await fixture({ fetch: (...request) => backend.fetch(...request) });
  const host = await f.mounting;
  try {
    backend.slow = true;
    const refresh = host.refresh();
    await tick();
    assert.equal(backend.waiting.length, 1);
    for (const letter of 'before ') f.callbacks.onInput({ type: 'text', text: letter });
    f.callbacks.onInput({ type: 'paste', text: 'pasted ' });
    f.callbacks.onInput({ type: 'text', text: '日本' });
    await settle();
    assert.equal(f.instances[0].draft, 'before pasted 日本', 'the answer is not awaited');
    // What was typed for one observation is not stale after the next.
    f.callbacks.onInput({ type: 'text', text: ' after' });
    backend.release();
    f.callbacks.onInput({ type: 'text', text: '!' });
    await refresh;
    await settle();
    assert.equal(f.instances[0].draft, 'before pasted 日本 after!');
    assert.deepEqual(f.errors, []);
  } finally { backend.release(); await host.dispose(); }
});

test('typing during a stream loses nothing, however many frames it presents', async () => {
  const feed = { claims: [], pages: [] };
  let batches = 0;
  const f = await fixture({ feed, fetch: async url => {
    if (url.pathname.endsWith('/live')) {
      if (++batches > 200) return new Promise(() => {});
      return jsonResponse({ continuity: 'continuous', cursor: batches });
    }
    return jsonResponse({ epoch: 'first' });
  } });
  const host = await f.mounting;
  try {
    let expected = '';
    for (let index = 0; index < 300; index++) {
      const text = `${index} `;
      expected += text;
      f.callbacks.onInput({ type: index % 7 ? 'text' : 'paste', text });
      if (index % 5 === 0) await tick();
    }
    for (let index = 0; index < 200 && f.instances[0].draft !== expected; index++) await settle(5);
    assert.equal(f.instances[0].draft, expected);
    assert.ok(batches > 1);
    assert.deepEqual(f.errors, []);
  } finally { await host.dispose(); }
});

test('only input with a position is stale after another frame', async () => {
  const f = await fixture(); const host = await f.mounting;
  try {
    const refresh = host.refresh();
    f.callbacks.onInput({ type: 'pointer', action: 'down' });
    f.callbacks.onInput({ type: 'wheel' });
    f.calls.length = 0;
    f.callbacks.onInput({ type: 'key', key: 'Enter', code: 'Enter' });
    // Occupies the queue ahead of the input, as a stream does.
    f.callbacks.onResize({ width: 180, height: 90, device_pixel_ratio: 1 });
    await refresh;
    await settle();
    assert.equal(f.calls.filter(call => call === 'input:key').length, 1);
    assert.ok(!f.calls.includes('input:pointer') && !f.calls.includes('input:wheel'), 'both were mapped against a replaced frame');
    f.callbacks.onInput({ type: 'pointer', action: 'down' });
    f.callbacks.onInput({ type: 'wheel' });
    await settle();
    assert.equal(f.calls.filter(call => call === 'input:pointer').length, 1);
    assert.ok(!f.calls.includes('input:wheel'), 'the click changed the frame');
  } finally { await host.dispose(); }
});

test('input names what was shown when it was made, which Rust fences dialogs with', async () => {
  const backend = slowBackend(), context = { value: 'composer' };
  const f = await fixture({ context, fetch: (...request) => backend.fetch(...request) });
  const host = await f.mounting;
  try {
    const session = f.instances[0], present = session.present;
    let release, entered;
    const painted = new Promise(resolve => { release = resolve; });
    const painting = new Promise(resolve => { entered = resolve; });
    session.present = async () => { entered(); await painted; context.value = 'dialog'; return true; };
    const refresh = host.refresh();
    await painting;
    // The dialog is being painted: the reader still sees the composer.
    f.callbacks.onInput({ type: 'key', key: 'Enter', code: 'Enter' });
    session.present = present;
    release();
    await refresh;
    f.callbacks.onInput({ type: 'key', key: 'Enter', code: 'Enter' });
    await settle();
    assert.deepEqual(session.contexts, ['composer', 'dialog']);
  } finally { await host.dispose(); }
});

test('typing goes on while a message is sent, and the next one waits for it', async () => {
  const backend = slowBackend();
  const f = await fixture({ enterSubmits: true, fetch: (...request) => backend.fetch(...request) });
  const host = await f.mounting;
  const enter = { type: 'key', key: 'Enter', code: 'Enter' };
  try {
    f.callbacks.onInput({ type: 'text', text: 'first' });
    f.callbacks.onInput(enter);
    f.callbacks.onInput({ type: 'text', text: 'second' });
    await settle();
    assert.equal(backend.submissions.length, 1);
    assert.equal(backend.submissions[0].body.text, 'first');
    assert.equal(f.instances[0].draft, 'second');
    f.callbacks.onInput(enter);
    f.callbacks.onInput({ type: 'text', text: 'third' });
    await settle();
    assert.equal(backend.submissions.length, 1, 'one at a time');
    assert.equal(f.instances[0].draft, 'second', 'what follows Enter waits with it');
    backend.submissions[0].answer();
    await settle(60);
    assert.equal(backend.submissions.length, 2);
    assert.equal(backend.submissions[1].body.text, 'second');
    assert.equal(f.instances[0].draft, 'third');
    // A failure returns nothing to a composer that holds the next draft; the retry is offered.
    backend.submissions[1].reject(new Error('offline'));
    await settle();
    assert.equal(f.instances[0].draft, 'third');
    assert.equal(f.states.at(-1).unresolvedSubmission, true);
    assert.ok(f.errors.length);
  } finally { await host.dispose(); }
});

test('a message that was just sent settles before the session is left', async () => {
  const backend = slowBackend();
  const f = await fixture({ enterSubmits: true, fetch: (...request) => backend.fetch(...request) });
  const host = await f.mounting;
  const enter = { type: 'key', key: 'Enter', code: 'Enter' };
  assert.equal(await host.settle(60000), 'sent', 'there is no message');
  for (const text of ['first', 'second']) {
    f.callbacks.onInput({ type: 'text', text });
    f.callbacks.onInput(enter);
  }
  f.callbacks.onInput({ type: 'text', text: 'draft' });
  let left = false;
  const leaving = host.settle(60000).then(outcome => { left = true; return outcome; });
  await settle();
  assert.equal(left, false);
  backend.submissions[0].answer();
  await settle(60);
  assert.equal(left, false, 'the second message is on its way');
  backend.submissions[1].answer();
  assert.equal(await leaving, 'sent');
  await host.dispose();
  assert.deepEqual(backend.submissions.map(({ body }) => body.text), ['first', 'second']);
  const kept = JSON.parse(f.recoveryState.value);
  assert.equal(JSON.parse(kept.submission).pending, null);
  assert.equal(kept.editor.text, 'draft');
});

test('a message that does not settle in time is kept for its retry', async () => {
  const backend = slowBackend();
  const f = await fixture({ enterSubmits: true, fetch: (...request) => backend.fetch(...request) });
  const host = await f.mounting;
  f.callbacks.onInput({ type: 'text', text: 'slow' });
  f.callbacks.onInput({ type: 'key', key: 'Enter', code: 'Enter' });
  assert.equal(await host.settle(20), 'unresolved');
  await host.dispose();
  assert.equal(backend.submissions.length, 1);
  assert.equal(JSON.parse(JSON.parse(f.recoveryState.value).submission).pending.text, 'slow');
});

test('leaving a session tells what became of its message, and of an earlier one nothing', async () => {
  for (const [answer, expected] of [
    [() => { throw new Error('offline'); }, 'unresolved'],
    [() => jsonResponse({ outcome: { type: 'too_long' } }), 'returned'],
  ]) {
    const f = await fixture({ enterSubmits: true, intents: [], capabilities: { managedPreparation: true },
      fetch: async (_url, options) => options.body ? answer() : jsonResponse({ epoch: 'first' }) });
    const host = await f.mounting;
    f.callbacks.onInput({ type: 'text', text: 'message' });
    f.callbacks.onInput({ type: 'key', key: 'Enter', code: 'Enter' });
    assert.equal(await host.settle(60000), expected);
    assert.equal(await host.settle(60000), 'sent', 'told already');
    await host.dispose();
  }
});

test('leaving a session tells of a message that waits for the retry of another', async () => {
  const f = await fixture({ enterSubmits: true, fetch: async (_url, options) => {
    if (options.body) throw new Error('offline');
    return jsonResponse({ epoch: 'first' });
  } });
  const host = await f.mounting;
  const enter = { type: 'key', key: 'Enter', code: 'Enter' };
  f.callbacks.onInput({ type: 'text', text: 'first' });
  f.callbacks.onInput(enter);
  assert.equal(await host.settle(60000), 'unresolved');
  f.callbacks.onInput({ type: 'text', text: 'second' });
  f.callbacks.onInput(enter);
  assert.equal(await host.settle(60000), 'unresolved');
  await host.dispose();
  assert.equal(f.bodies.length, 1);
});

test('leaving a session tells of a returned draft that is too long to keep', async () => {
  const f = await fixture({ enterSubmits: true, intents: [], capabilities: { managedPreparation: true },
    fetch: async (_url, options) => jsonResponse(options.body ? { outcome: { type: 'too_long' } } : { epoch: 'first' }) });
  const host = await f.mounting, session = f.instances[0], exporting = session.export_recovery;
  session.export_recovery = () => {
    if (session.pending === null && session.draft.includes('long')) throw new Error('draft exceeds recovery limit');
    return exporting.call(session);
  };
  f.callbacks.onInput({ type: 'text', text: 'long' });
  await settle();
  f.callbacks.onInput({ type: 'key', key: 'Enter', code: 'Enter' });
  assert.equal(await host.settle(60000), 'unkept');
  await host.dispose();
});

test('leaving a session tells of a message that is too long when its turn comes', async () => {
  const backend = slowBackend(), intents = [];
  const f = await fixture({ enterSubmits: true, intents, fetch: (...request) => backend.fetch(...request) });
  const host = await f.mounting;
  const enter = { type: 'key', key: 'Enter', code: 'Enter' };
  for (const text of ['first', 'second']) {
    f.callbacks.onInput({ type: 'text', text });
    f.callbacks.onInput(enter);
  }
  const leaving = host.settle(60000);
  await settle();
  f.instances[0].admit_submission = () => { intents.push({ type: 'unavailable', message: 'too long', unsent: true }); return false; };
  backend.submissions[0].answer();
  assert.equal(await leaving, 'returned');
  await host.dispose();
  assert.equal(backend.submissions.length, 1);
  assert.equal(JSON.parse(f.recoveryState.value).editor.text, 'second');
});

test('opening a session waits a few times for a busy backend, and for nothing else', async () => {
  for (const [code, failures, reads] of [['browser_busy', 2, 3], ['browser_busy', 99, 5], ['session_unavailable', 1, 1]]) {
    let asked = 0;
    const f = await fixture({ fetch: async () => jsonResponse(asked++ < failures ? { schema_version: 1, error: code } : { epoch: 'first' }) });
    const opened = await f.mounting.then(async host => { await host.dispose(); return true; }, error => error.cause.code);
    assert.equal(opened, failures < reads ? true : code);
    assert.equal(asked, reads);
    assert.equal(f.errors.length, opened === true ? 0 : 1, 'only the last failure is told');
  }
});

test('a session that is left while it waits for the backend asks no more', async () => {
  const lifetime = new AbortController();
  let asked = 0;
  const f = await fixture({ signal: lifetime.signal, fetch: async () => { asked++; return jsonResponse({ schema_version: 1, error: 'browser_busy' }); } });
  await settle();
  lifetime.abort();
  await assert.rejects(f.mounting);
  assert.equal(asked, 1);
});

test('a message found too long by its preparation is a draft again and the next one is not sent', async () => {
  let answer, sends = 0, tooLong = true;
  const f = await fixture({ enterSubmits: true, intents: [], capabilities: { managedPreparation: true }, fetch: async (url, options) => {
    if (!options.body) return jsonResponse({ epoch: 'first' });
    if (url.pathname.endsWith('/prepare-submission')) {
      if (!tooLong) return jsonResponse({ outcome: { type: 'submission_prepared', managed: {} } });
      return await new Promise(resolve => { answer = () => resolve(jsonResponse({ outcome: { type: 'too_long' } })); });
    }
    sends++;
    return jsonResponse({ submission_id: ID });
  } });
  const host = await f.mounting;
  const session = f.instances[0], enter = { type: 'key', key: 'Enter', code: 'Enter' };
  try {
    f.callbacks.onInput({ type: 'text', text: 'long' });
    f.callbacks.onInput(enter);
    await settle();
    f.callbacks.onInput({ type: 'text', text: 'next' });
    f.callbacks.onInput(enter);
    await settle();
    answer();
    await settle(60);
    assert.equal(sends, 0);
    assert.equal(session.pending, null);
    assert.equal(session.draft, 'long\n\nnext');
    assert.deepEqual(f.errors, ['too long']);
    assert.equal(JSON.parse(f.recoveryState.value).editor.text, 'long\n\nnext');
    assert.equal(f.states.at(-1).unresolvedSubmission, false);
    // Enter works again.
    tooLong = false;
    session.draft = 'short';
    f.callbacks.onInput(enter);
    await settle(60);
    assert.equal(sends, 1);
    assert.equal(session.draft, '');
  } finally { await host.dispose(); }
});

test('a refusal to prepare that is final gives the message back, any other is retried', async () => {
  let code = 'browser_busy', prepares = 0, sends = 0;
  const f = await fixture({ enterSubmits: true, intents: [], capabilities: { managedPreparation: true }, fetch: async (url, options) => {
    if (!options.body) return jsonResponse({ epoch: 'first' });
    if (url.pathname.endsWith('/prepare-submission')) { prepares++; return jsonResponse({ schema_version: 1, error: code }); }
    sends++;
    return jsonResponse({ submission_id: ID });
  } });
  const host = await f.mounting;
  const session = f.instances[0];
  try {
    f.callbacks.onInput({ type: 'text', text: '/native steer turn go' });
    f.callbacks.onInput({ type: 'key', key: 'Enter', code: 'Enter' });
    await settle(60);
    assert.ok(session.pending);
    assert.match(f.errors.join(), /operation failed/);
    f.errors.length = 0;
    code = 'native_backend_unavailable';
    session.draft = '';
    session.detached = '/native steer turn go';
    await host.retrySubmission();
    await settle(60);
    assert.equal(prepares, 2);
    assert.equal(sends, 0);
    assert.equal(session.pending, null);
    assert.equal(session.draft, '/native steer turn go');
    assert.deepEqual(f.errors, ['no native backend']);
    assert.equal(f.states.at(-1).unresolvedSubmission, false);
  } finally { await host.dispose(); }
});

test('a message that the agent refuses is a draft again and the next one is not sent', async () => {
  let answer, sends = 0;
  const f = await fixture({ enterSubmits: true, intents: [], fetch: async (url, options) => {
    if (!options.body) return jsonResponse({ epoch: 'first' });
    sends++;
    await new Promise(resolve => { answer = resolve; });
    return jsonResponse({ refused: true });
  } });
  const host = await f.mounting;
  const session = f.instances[0];
  const enter = { type: 'key', key: 'Enter', code: 'Enter' };
  try {
    f.callbacks.onInput({ type: 'text', text: 'first' });
    f.callbacks.onInput(enter);
    await settle();
    f.callbacks.onInput({ type: 'text', text: 'second' });
    f.callbacks.onInput(enter);
    await settle();
    answer();
    await settle(60);
    assert.equal(sends, 1);
    assert.equal(session.pending, null);
    assert.equal(session.draft, 'first\n\nsecond');
    assert.deepEqual(f.errors, ['not taken']);
    assert.equal(f.states.at(-1).unresolvedSubmission, false);
  } finally { await host.dispose(); }
});

test('Enter during a retry that sends the returned draft reports nothing', async () => {
  const backend = slowBackend();
  const f = await fixture({ enterSubmits: true, fetch: (...request) => backend.fetch(...request) });
  const host = await f.mounting;
  const enter = { type: 'key', key: 'Enter', code: 'Enter' };
  try {
    f.callbacks.onInput({ type: 'text', text: 'first' });
    f.callbacks.onInput(enter);
    await settle();
    backend.submissions[0].reject(new Error('offline'));
    await settle(60);
    assert.equal(f.instances[0].draft, 'first');
    f.errors.length = 0;
    const retried = host.retrySubmission();
    await settle();
    f.callbacks.onInput(enter);
    await settle();
    backend.submissions[1].answer();
    await retried;
    await settle(60);
    assert.equal(backend.submissions.length, 2);
    assert.equal(f.instances[0].draft, '');
    assert.deepEqual(f.errors, []);
  } finally { await host.dispose(); }
});

test('an answer reaches the backend although its frame fails, and although it is full of quotes', async () => {
  const action = { type: 'interaction', interaction_id: 'q', input: { type: 'change', value: '"'.repeat(31000) } };
  const intents = [], controls = [];
  const f = await fixture({ intents, fetch: async (url, options) => {
    if (url.pathname.endsWith('/control')) {
      controls.push(JSON.parse(options.body).action);
      return jsonResponse({ schema_version: 1, outcome: { type: 'none' } });
    }
    return jsonResponse({ epoch: 'first' });
  } });
  const host = await f.mounting;
  try {
    const session = f.instances[0], present = session.present;
    session.present = async () => { session.present = present; throw new Error('output failed'); };
    intents.push({ type: 'control', action_json: JSON.stringify(action) });
    f.callbacks.onInput({ type: 'key', key: 'x', code: 'KeyX' });
    await settle(60);
    assert.deepEqual(controls, [action]);
    assert.ok(f.errors.length, 'the frame is still reported');
    f.callbacks.onInput({ type: 'text', text: 'on' });
    await settle();
    assert.equal(session.draft, 'on');
  } finally { await host.dispose(); }
});

test('input waits for the answer of a dialog, then goes on in order', async () => {
  let answer;
  const action = { type: 'interaction', interaction_id: 'q', input: { type: 'submit' } };
  const f = await fixture({ intents: [], fetch: async (url, options) => {
    if (url.pathname.endsWith('/control')) {
      return await new Promise(resolve => { answer = () => resolve(jsonResponse({ schema_version: 1, outcome: { type: 'none' } })); });
    }
    return jsonResponse(options.body ? { submission_id: ID } : { epoch: 'first' });
  } });
  const host = await f.mounting;
  try {
    const session = f.instances[0];
    let sent = false;
    session.take_intents = () => {
      if (sent) return '[]';
      sent = true;
      return JSON.stringify([{ type: 'control', action_json: JSON.stringify(action) }]);
    };
    f.callbacks.onInput({ type: 'text', text: 'a' });
    f.callbacks.onInput({ type: 'key', key: 'Enter', code: 'Enter' });
    await settle();
    const held = f.calls.filter(call => call.startsWith('input:')).length;
    f.callbacks.onInput({ type: 'text', text: 'b' });
    await settle();
    assert.equal(f.calls.filter(call => call.startsWith('input:')).length, held);
    answer();
    await settle(60);
    assert.equal(session.draft, 'ab');
  } finally { await host.dispose(); }
});

test('the copy and cut commands of the browser take the selection of the last frame at once', async () => {
  const context = { value: 'composer' }, selection = { value: { text: 'selected', editable: false } };
  const f = await fixture({ context, selection });
  const host = await f.mounting;
  const command = type => {
    const event = { type, data: {}, prevented: false, preventDefault() { this.prevented = true; } };
    event.clipboardData = { setData(kind, text) { event.data[kind] = text; } };
    f.listeners[type](event);
    return [event.data['text/plain'], event.prevented];
  };
  const cuts = () => f.calls.filter(call => call === 'cut').length;
  try {
    assert.deepEqual(command('copy'), ['selected', true]);
    assert.deepEqual(command('cut'), [undefined, false], 'the transcript stays');
    selection.value = { text: 'x'.repeat(100_000), editable: true };
    assert.deepEqual(command('copy'), ['selected', true], 'what is shown');
    await host.refresh();
    assert.equal(command('copy')[0].length, 100_000);
    assert.equal(cuts(), 0);
    assert.equal(command('cut')[0].length, 100_000);
    assert.deepEqual(command('cut'), [undefined, false], 'the first one still waits');
    await settle();
    assert.equal(cuts(), 1);
    selection.value = null;
    await host.refresh();
    assert.deepEqual(command('copy'), [undefined, false]);
    assert.deepEqual(f.errors, []);
  } finally { await host.dispose(); }
});

test('a failing recovery export fails nothing else and is reported once', async () => {
  const recoveryState = {};
  const f = await fixture({ recoveryState, enterSubmits: true }); const host = await f.mounting;
  try {
    f.callbacks.onInput({ type: 'text', text: 'kept' });
    await settle();
    const session = f.instances[0], kept = recoveryState.value, exporting = session.export_recovery;
    assert.equal(JSON.parse(kept).editor.text, 'kept');
    session.export_recovery = () => { throw new Error('too large'); };
    const accepted = () => f.calls.filter(call => call === 'accept:first').length;
    const before = accepted();
    await host.refresh(); await host.refresh();
    assert.equal(accepted(), before + 2);
    f.callbacks.onInput({ type: 'text', text: ' and sent' });
    f.callbacks.onInput({ type: 'key', key: 'Enter', code: 'Enter' });
    await settle();
    assert.ok(f.calls.includes('settled'));
    assert.equal(f.errors.length, 1);
    assert.match(f.errors[0], /draft cannot be kept/);
    assert.equal(recoveryState.value, kept);
    session.export_recovery = exporting;
    await host.refresh();
    assert.notEqual(recoveryState.value, kept);
  } finally { await host.dispose(); }
});

// Holds the input behind a second message until the first is sent.
async function heldInput() {
  let release;
  const sent = new Promise(resolve => { release = resolve; });
  const f = await fixture({ enterSubmits: true, fetch: async (url, options) => {
    if (options.body) await sent;
    return jsonResponse(options.body ? { submission_id: ID } : { epoch: 'first' });
  } });
  const host = await f.mounting, enter = { type: 'key', key: 'Enter', code: 'Enter' };
  for (const text of ['one', 'two']) {
    f.callbacks.onInput({ type: 'text', text });
    f.callbacks.onInput(enter);
  }
  await settle();
  assert.equal(f.instances[0].draft, 'two');
  return { f, host, enter, release };
}

test('pointer events never take the place of keys, text and focus', async () => {
  const { f, host, enter, release } = await heldInput();
  try {
    f.calls.length = 0;
    for (let index = 0; index < 1000; index++) {
      f.callbacks.onInput({ type: 'pointer', action: 'move', x: index, y: 0, button: 0, buttons: 0 });
      f.callbacks.onInput({ type: 'wheel', x: 0, y: 0, delta_x: 0, delta_y: 1 });
      if (index % 100 === 0) f.callbacks.onInput({ type: 'text', text: String(index / 100) });
    }
    f.callbacks.onInput({ type: 'focus', focused: false });
    f.callbacks.onInput({ type: 'paste', text: '!' });
    f.callbacks.onInput(enter);
    assert.deepEqual(f.errors, []);
    release();
    await settle(200);
    assert.deepEqual(f.bodies.map(body => JSON.parse(body).text), ['one', 'two', '0123456789!']);
    assert.ok(f.calls.includes('input:focus'));
    assert.ok(!f.calls.includes('input:wheel'), 'the frame they belong to is gone');
    assert.deepEqual(f.errors, []);
  } finally { release(); await host.dispose(); }
});

test('waiting keys share one frame', async () => {
  const f = await fixture(); const host = await f.mounting;
  try {
    const session = f.instances[0], present = session.present;
    let release, frames = 0;
    const painted = new Promise(resolve => { release = resolve; });
    session.present = async () => { if (++frames === 1) await painted; return true; };
    f.callbacks.onInput({ type: 'key', key: 'Backspace', code: 'Backspace' });
    await settle();
    for (let index = 0; index < 50; index++) f.callbacks.onInput({ type: 'key', key: 'Backspace', code: 'Backspace', repeat: true });
    release();
    await settle();
    assert.equal(f.calls.filter(call => call === 'input:key').length, 51);
    assert.equal(frames, 2);
    session.present = present;
  } finally { await host.dispose(); }
});

test('artifact port uses fenced requests, exact offsets, bounded bytes and no paths', async () => {
  let body;
  const f = await fixture({ fetch: async (url, options) => {
    if (url.pathname.endsWith('/artifact')) {
      body = options.body;
      return response([new TextEncoder().encode('{"reference_key":"image","content_type":"image/png","bytes":[137,80,78,71],"offset":18446744073709551611,"total_bytes":18446744073709551615}')]);
    }
    return jsonResponse({ epoch: 'first' });
  } });
  const host = await f.mounting;
  try {
    const range = await host.readArtifact('item', 'image', 18446744073709551611n, 16);
    assert.match(body, /"offset":18446744073709551611/);
    assert.deepEqual([...range.bytes], [137,80,78,71]);
    assert.equal(range.contentType, 'image/png');
    await assert.rejects(host.readArtifact('item', 'image', 1), /invalid/);
    await assert.rejects(host.readArtifact('item', 'image', 0n, 131073), /invalid/);
  } finally { await host.dispose(); }
});

test('committed semantic mirror is atomic, passive, text-only and clears on empty frame', () => {
  const root = {
    nodes: [],
    ownerDocument: { createElement() { return { dataset: {}, attributes: {}, setAttribute(key, value) { this.attributes[key] = value; } }; } },
    replaceChildren(...nodes) { this.nodes = nodes; },
  };
  const region = { id: 'question/one', role: 'button', area: { x: 1, y: 1, width: 2, height: 1 }, label: '<script>', text: 'literal', disabled: true, focused: true };
  commitSemanticRegions(root, [region]);
  assert.equal(root.nodes[0].attributes['aria-label'], '<script>');
  assert.equal(root.nodes[0].textContent, 'literal');
  assert.equal(root.nodes[0].onclick, undefined);
  assert.equal(root.nodes[0].attributes['aria-disabled'], 'true');
  const previous = root.nodes;
  assert.throws(() => commitSemanticRegions(root, [region, region]), /invalid/);
  assert.equal(root.nodes, previous);
  assert.throws(() => commitSemanticRegions(root, [{ ...region, area: { ...region.area, width: 0 } }]), /invalid/);
  commitSemanticRegions(root, []);
  assert.deepEqual(root.nodes, []);
});

function platformFixture(options = {}) {
  const nodes = [];
  const document = { createElement(tag) {
    return { tag, children: [], events: {}, attributes: {},
      append(...children) { this.children.push(...children); },
      addEventListener(type, callback) { this.events[type] = callback; },
      setAttribute(key, value) { this.attributes[key] = value; },
      showModal() { this.open = true; }, focus() {}, select() {},
    };
  } };
  const root = { ownerDocument: document, nodes, append(node) { this.nodes.push(node); }, replaceChildren() { this.nodes.length = 0; } };
  const errors = [];
  const environment = { location: { origin: 'https://ui.example' }, navigator: {}, ...options.environment };
  const ports = createBrowserPlatformPorts({ root, environment, signal: options.signal, onError: value => errors.push(value) });
  return { root, ports, errors, children: () => root.nodes[0]?.children ?? [] };
}

test('packaged platform ports confirm safe navigation and leave no active link after abort', async () => {
  const controller = new AbortController();
  const f = platformFixture({ signal: controller.signal });
  await f.ports.navigate('https://example.com/path');
  const anchor = f.children().find(node => node.tag === 'a');
  assert.equal(anchor.href, 'https://example.com/path');
  assert.equal(anchor.target, '_blank');
  assert.equal(anchor.rel, 'noopener noreferrer');
  assert.equal(anchor.referrerPolicy, 'no-referrer');
  await assert.rejects(f.ports.navigate('javascript:alert(1)'), /unsafe/);
  await assert.rejects(f.ports.navigate('https://user:password@example.com'), /unsafe/);
  assert.equal(f.root.nodes.length, 1);
  controller.abort();
  assert.equal(f.root.nodes.length, 0);
  await assert.rejects(f.ports.navigate('https://example.com'), /disposed/);
});

test('packaged clipboard has explicit gesture/manual fallback and late denial cannot replace a newer dialog', async () => {
  let reject;
  const f = platformFixture({ environment: { navigator: { clipboard: { writeText: () => new Promise((_, fail) => { reject = fail; }) } } } });
  const copy = f.ports.writeClipboard('selected text');
  await f.ports.navigate('https://example.com');
  reject(new Error('permission denied'));
  await copy;
  assert.equal(f.children().find(node => node.tag === 'a').href, 'https://example.com/');
  f.ports.dispose();
  const fallback = platformFixture();
  await fallback.ports.writeClipboard('<script>literal</script>');
  const text = fallback.children().find(node => node.tag === 'textarea');
  assert.equal(text.value, '<script>literal</script>');
  assert.equal(text.readOnly, true);
  assert.equal(fallback.children().filter(node => node.tag === 'button').length, 2);
  fallback.ports.dispose();
});

test('packaged artifact download uses canonical endpoint and viewer never interprets HTML', async () => {
  const f = platformFixture();
  let release;
  const request = '{"revision":18446744073709551615,"item_id":"item","reference_key":"original","offset":0,"length":131072}';
  const url = new URL('https://ui.example/api/session-view/artifact/download');
  url.searchParams.set('token', 'launch'); url.searchParams.set('request', request);
  await f.ports.consumeArtifact({ bytes: new TextEncoder().encode('<script>bad()</script>'), contentType: 'text/html', json: '{"offset":0,"total_bytes":40}', downloadURL: url.href,
    readNext: () => new Promise(resolve => { release = resolve; }) });
  const anchor = f.children().find(node => node.tag === 'a');
  assert.equal(new URL(anchor.href).pathname, '/api/session-view/artifact/download');
  assert.equal(new URL(anchor.href).searchParams.get('request'), request);
  assert.equal(anchor.download, 'artifact');
  assert.equal(anchor.referrerPolicy, 'no-referrer');
  assert.equal(anchor.rel, 'noopener noreferrer');
  const preview = f.children().find(node => node.tag === 'pre');
  assert.equal(preview.textContent, '<script>bad()</script>');
  const next = f.children().find(node => node.textContent === 'Read next range');
  next.events.click();
  assert.equal(next.disabled, true);
  f.ports.dispose();
  release({ bytes: new Uint8Array([65]), json: '{"offset":1,"total_bytes":2}' });
  await tick();
  assert.equal(preview.textContent, '<script>bad()</script>');
  assert.equal(f.root.nodes.length, 0);
  const hostile = platformFixture();
  await assert.rejects(hostile.ports.consumeArtifact({ bytes: new Uint8Array([1]), json: '{}', downloadURL: 'https://evil.example/path' }), /unsafe/);
  hostile.ports.dispose();
});

test('producer intents use control uncertainty lock with no automatic retry', async () => {
  const intents = [{ type: 'producer', action_json: '{"type":"interaction","input":{"type":"cancel"}}' }];
  let attempts = 0;
  const f = await fixture({ intents, fetch: async url => {
    if (url.pathname.endsWith('/control')) { attempts++; throw new Error('ambiguous'); }
    return jsonResponse({ epoch: 'first' });
  } });
  const host = await f.mounting;
  f.callbacks.onInput({ type: 'key' }); await settle(); await host.refresh();
  assert.equal(attempts, 1);
  assert.equal(f.states.at(-1).controlUncertain, true);
  intents.push({ type: 'producer', action_json: '{"type":"interaction","input":{"type":"cancel"}}' });
  f.callbacks.onInput({ type: 'key' }); await settle(); await host.refresh();
  assert.equal(attempts, 1);
  await host.dispose();
});

test('artifact intent constructs exact canonical download request and incremental reads are bounded', async () => {
  let consumer, ranges = 0;
  const intents = [{ type: 'artifact', item_id: 'item', reference_key: 'original' }];
  const f = await fixture({ intents, capabilities: { consumeArtifact(value) { consumer = value; } }, fetch: async (url, options) => {
    if (url.pathname.endsWith('/artifact')) {
      ranges++;
      const offset = JSON.parse(options.body).offset;
      return jsonResponse({ artifact_id: 'artifact', reference_key: 'original', reference_revision: 1, finalized: true, complete: true, offset, total_bytes: 2, content_type: 'text/plain', bytes: [offset + 65] });
    }
    return jsonResponse({ epoch: 'first' });
  } });
  const host = await f.mounting;
  try {
    f.callbacks.onInput({ type: 'key' }); await settle(); await host.refresh();
    assert.ok(consumer);
    const url = new URL(consumer.downloadURL);
    assert.equal(url.pathname, '/api/session-view/artifact/download');
    assert.equal(url.searchParams.get('token'), 'private-launch');
    assert.match(url.searchParams.get('request'), /"revision":18446744073709551615/);
    assert.match(url.searchParams.get('request'), /"offset":0/);
    assert.deepEqual([...consumer.bytes], [65]);
    const next = consumer.readNext();
    await assert.rejects(consumer.readNext(), /expired/);
    assert.deepEqual([...(await next).bytes], [66]);
    assert.equal(await consumer.readNext(), null);
    assert.equal(ranges, 2);
  } finally { await host.dispose(); }
  await assert.rejects(consumer.readNext(), /expired/);
});

test('download preflight suppresses unsafe complete downloads and preserves incremental viewer', async () => {
  for (const metadata of [
    { finalized: false, complete: true, total_bytes: 1 },
    { finalized: true, complete: false, total_bytes: 1 },
    { finalized: true, complete: true, total_bytes: 67108865 },
  ]) {
    let consumer;
    const f = await fixture({ intents: [{ type: 'artifact', item_id: 'i', reference_key: 'r' }], capabilities: { consumeArtifact: value => { consumer = value; } },
      fetch: async url => url.pathname.endsWith('/artifact')
        ? jsonResponse({ ...metadata, offset: 0, reference_key: 'r', bytes: [65] }) : jsonResponse({ epoch: 'first' }) });
    const host = await f.mounting;
    f.callbacks.onInput({ type: 'key' }); await settle(); await host.refresh();
    assert.equal(consumer.downloadURL, undefined);
    assert.match(consumer.downloadUnavailable, /Incremental viewing remains available/);
    assert.equal(typeof consumer.readNext, 'function');
    const platform = platformFixture();
    await platform.ports.consumeArtifact(consumer);
    assert.equal(platform.children().some(node => node.tag === 'a'), false);
    assert.equal(platform.children().find(node => node.attributes.role === 'status').textContent, consumer.downloadUnavailable);
    platform.ports.dispose();
    await host.dispose();
  }
});

test('stalled platform port cannot retain WASM after disposal', async () => {
  let started;
  const entered = new Promise(resolve => { started = resolve; });
  const f = await fixture({ intents: [{ type: 'clipboard', text: 'copy' }], capabilities: {
    writeClipboard() { started(); return new Promise(() => {}); },
  } });
  const host = await f.mounting;
  f.callbacks.onInput({ type: 'key' });
  await entered;
  await host.dispose();
  assert.equal(f.instances[0].freed, true);
  assert.equal(f.calls.filter(value => value === 'free').length, 1);
});

test('automatic producer visuals forward opaque exact bytes and redraw only on native acceptance', async () => {
  const original = '{ "opaque": [60,115,99,114,105,112,116], "revision":18446744073709551615 }';
  const received = [], requests = [];
  const references = ['source', 'diff', 'shell'].map(reference_key => ({ item_id: 'producer-item', reference_key, offset: '18446744073709551615', length: 65536 }));
  const f = await fixture({ visualReferences: references, acceptVisual: json => { received.push(json); return true; }, fetch: async (url, options) => {
    if (url.pathname.endsWith('/artifact')) {
      requests.push(options.body);
      return response([new TextEncoder().encode(original)]);
    }
    return jsonResponse({ epoch: 'first' });
  } });
  const host = await f.mounting;
  try {
    await settle(60);
    assert.deepEqual(received, [original, original, original]);
    assert.equal(requests.length, 3);
    for (const body of requests) {
      assert.match(body, /"offset":18446744073709551615/);
      assert.match(body, /"revision":18446744073709551615/);
      assert.match(body, /"length":65536/);
    }
    assert.equal(f.calls.filter(value => value === 'visual-accept').length, 3);
    assert.ok(f.calls.filter(value => value === 'present').length >= 4);
  } finally { await host.dispose(); }
});

test('producer fetch does not block input and resize, revision, disposal reject late responses', async () => {
  for (const invalidation of ['resize', 'revision', 'dispose']) {
    let release, started;
    const entered = new Promise(resolve => { started = resolve; });
    const f = await fixture({ visualReferences: [{ item_id: 'i', reference_key: 'source', offset: '0', length: 65536 }], fetch: async url => {
      if (url.pathname.endsWith('/artifact')) {
        started(); return new Promise(resolve => { release = resolve; });
      }
      return jsonResponse({ epoch: 'first' });
    } });
    const host = await f.mounting;
    await entered;
    f.callbacks.onInput({ type: 'key', text: 'draft while fetching' });
    for (let i = 0; i < 5 && !f.calls.includes('input:key'); i++) await tick();
    assert.ok(f.calls.includes('input:key'));
    if (invalidation === 'resize') f.callbacks.onResize({ width: 180, height: 90, device_pixel_ratio: 1 });
    if (invalidation === 'dispose') await host.dispose();
    else await host.refresh();
    assert.ok(f.calls.some(value => value === 'input:key'));
    release(jsonResponse({ opaque: 'late' }));
    for (let i = 0; i < 5; i++) await tick();
    assert.equal(f.calls.includes('visual-accept'), false, invalidation);
    assert.equal(f.calls.filter(value => value === 'visual-fail').length, 1, invalidation);
    await host.dispose();
    assert.equal(f.instances[0].freed, true);
  }
});

test('lease ABI forwards native request verbatim with floored monotonic bigint time', async () => {
  const request = '{ "revision":18446744073709551615, "offset":18446744073709551615, "length":65536, "reference_key":"opaque" }';
  const original = '{ "opaque_producer": "not interpreted by browser", "revision":18446744073709551615 }';
  let body, receipt;
  const f = await fixture({ visualReferences: [{ lease: { claim: 'opaque-claim', request_json: request } }],
    acceptVisual: (json, claim, now) => { receipt = { json, claim, now }; return false; },
    fetch: async (url, options) => {
      if (url.pathname.endsWith('/artifact')) { body = options.body; return response([new TextEncoder().encode(original)]); }
      return jsonResponse({ epoch: 'first' });
    } });
  const host = await f.mounting;
  await settle();
  assert.equal(body, request);
  assert.deepEqual(receipt, { json: original, claim: 'opaque-claim', now: 1234n });
  const paints = f.calls.filter(value => value === 'present').length;
  for (let i = 0; i < 5; i++) await tick();
  assert.equal(f.calls.filter(value => value === 'present').length, paints);
  assert.equal(f.calls.includes('visual-fail'), false);
  await host.dispose();
});

test('lease failures release exactly once on transport, rejection, timeout and invalid request', async () => {
  for (const mode of ['transport', 'reject', 'timeout', 'invalid-request']) {
    const f = await fixture({ timeout: 10,
      visualReferences: [mode === 'invalid-request' ? { lease: { request_json: null } } : { item_id: 'i', reference_key: 'r', offset: '0', length: 65536 }],
      acceptVisual: () => { throw new Error('native rejected expired or invalid lease'); },
      fetch: async url => {
        if (url.pathname.endsWith('/artifact')) {
          if (mode === 'transport') throw new Error('network failed');
          if (mode === 'timeout') return new Promise(() => {});
          return jsonResponse({ opaque: true });
        }
        return jsonResponse({ epoch: 'first' });
      } });
    const host = await f.mounting;
    for (let i = 0; i < 30 && !f.calls.includes('visual-fail'); i++) await new Promise(resolve => setTimeout(resolve, 2));
    await settle();
    assert.equal(f.calls.filter(value => value === 'visual-fail').length, 1, mode);
    assert.ok(f.errors.length, mode);
    await host.dispose();
    assert.equal(f.calls.filter(value => value === 'visual-fail').length, 1, mode);
  }
});

test('visual discovery rejects oversized ranges before transport and failed producers do not spin', async () => {
  for (const length of [65537, 0, 65536]) {
    let requests = 0;
    const f = await fixture({ visualReferences: [{ item_id: 'i', reference_key: 'r', offset: '0', length }], fetch: async url => {
      if (url.pathname.endsWith('/artifact')) { requests++; throw new Error('unavailable'); }
      return jsonResponse({ epoch: 'first' });
    } });
    const host = await f.mounting;
    for (let i = 0; i < 5; i++) await tick();
    assert.equal(requests, length === 65536 ? 1 : 0);
    assert.ok(f.errors.length);
    await host.dispose();
  }
});

test('artifact ranges reject wrong offsets, overflow, quoted integer metadata and wrong reference', async () => {
  for (const range of [
    { offset: 1, total_bytes: 2, bytes: [1], reference_key: 'r' },
    { offset: 0, total_bytes: 0, bytes: [1], reference_key: 'r' },
    { offset: '0', total_bytes: '1', bytes: [1], reference_key: 'r' },
    { offset: 0, total_bytes: 1, bytes: [1], reference_key: 'other' },
  ]) {
    const f = await fixture({ fetch: async url => url.pathname.endsWith('/artifact') ? jsonResponse(range) : jsonResponse({ epoch: 'first' }) });
    const host = await f.mounting;
    await assert.rejects(host.readArtifact('i', 'r'), /invalid/);
    await host.dispose();
  }
});

test('page frames load their libraries through Rust-named artifact ranges before their document', async () => {
  const pages = {
    overlays: [{ key: 'block', source: 'flow@1', x: 0, y: 0, width: 10, height: 4, clipped_top: 0, rows: 4, title: 'Flow' }],
    requests: ['{"artifact_id":"call-page-1","reference_key":"page-library/aa","offset":0,"length":65536}',
      '{"artifact_id":"call-page-1","reference_key":"page-library/aa","offset":65536,"length":65536}'],
    accepted: [],
    document: () => null,
  };
  const artifactBodies = [];
  const f = await fixture({ pages, fetch: async (url, options) => {
    if (url.pathname === '/api/session-view/artifact') {
      artifactBodies.push(options.body);
      return jsonResponse({ reference_key: 'page-library/aa', offset: artifactBodies.length - 1, total_bytes: 2, bytes: [1] });
    }
    return jsonResponse({ epoch: 'first' });
  } });
  const host = await f.mounting;
  try {
    const documents = () => f.calls.filter(call => call === 'document:block').length;
    for (let index = 0; index < 20 && documents() < 2; index++) await tick();
    const before = documents();
    for (let index = 0; index < 100 && (pages.accepted.length < 2 || documents() === before); index++) await tick();
    assert.deepEqual(artifactBodies, [
      '{"artifact_id":"call-page-1","reference_key":"page-library/aa","offset":0,"length":65536}',
      '{"artifact_id":"call-page-1","reference_key":"page-library/aa","offset":65536,"length":65536}',
    ], 'JS carries exactly the requests Rust prepared');
    assert.equal(pages.accepted.length, 2);
    assert.equal(JSON.parse(pages.accepted[1]).offset, 1);
    assert.ok(documents() > before, 'a loaded library presents again');
    const presents = f.calls.filter(call => call === 'present').length;
    for (let index = 0; index < 10; index++) await tick();
    assert.equal(f.calls.filter(call => call === 'present').length, presents, 'nothing left to load: no presentation loop');
  } finally { await host.dispose(); }
});

test('a streaming page keeps one frame, takes throttled updates and hands over to the complete page', async () => {
  const elements = [];
  const document = { createElement(tag) {
    const element = { tag, style: {}, attributes: {}, children: [], removed: false,
      setAttribute(key, value) { this.attributes[key] = value; },
      append(...children) { this.children.push(...children); },
      remove() { this.removed = true; } };
    if (tag === 'iframe') element.contentWindow = { posted: [], postMessage(message) { this.posted.push(message); } };
    elements.push(element);
    return element;
  }, append() {} };
  const frame = (key, source, extra = {}) => ({ key, source, x: 0, y: 0, width: 10, height: 4, clipped_top: 0, rows: 4, title: key, ...extra });
  const pages = {
    overlays: [frame('stream', 'stream@1', { streaming: true })],
    requests: [], accepted: [],
    document: (key, source) => `<doc ${key} ${source}>`,
    streamHtml: (key, source) => `<p>${source}</p>`,
  };
  const f = await fixture({ pages, document, fetch: async () => jsonResponse({ epoch: 'first' }) });
  const host = await f.mounting;
  const container = document;
  void container;
  const iframes = () => elements.filter(element => element.tag === 'iframe');
  const documents = key => f.calls.filter(call => call === `document:${key}`).length;
  const wait = ms => new Promise(resolve => setTimeout(resolve, ms));
  try {
    for (let index = 0; index < 50 && documents('stream') === 0; index++) await tick();
    assert.equal(documents('stream'), 1);
    const streamed = iframes()[0];
    assert.equal(streamed.srcdoc, '<doc stream stream@1>');

    // Updates within the throttle window coalesce: only the latest is posted, and the frame
    // is never rebuilt.
    for (const source of ['stream@2', 'stream@3', 'stream@4']) {
      pages.overlays = [frame('stream', source, { streaming: true })];
      await host.acknowledgeControl();
    }
    await wait(250);
    assert.equal(documents('stream'), 1, 'the streaming frame is not rebuilt');
    assert.deepEqual(streamed.contentWindow.posted, [{ bcodePage: 'stream', html: '<p>stream@4</p>' }]);

    // The complete page names the streamed frame: it stays until the new frame reports.
    pages.overlays = [frame('final', 'final@1', { predecessor: 'stream' })];
    await host.acknowledgeControl();
    const complete = iframes()[1];
    assert.equal(complete.srcdoc, '<doc final final@1>');
    const wraps = elements.filter(element => element.tag === 'div');
    assert.equal(wraps[0].removed, false, 'the streamed frame stays meanwhile');
    assert.equal(wraps[1].style.visibility, 'hidden');
    f.listeners.message({ source: complete.contentWindow, data: { bcodePage: 'height', height: 64 } });
    assert.equal(wraps[0].removed, true, 'the streamed frame goes once the page reported');
    assert.equal(wraps[1].style.visibility, '');
  } finally { await host.dispose(); }
});

// A mounted page frame `ask`, and what the host shows for it.
async function askingPage() {
  const elements = [];
  const document = { createElement(tag) {
    const element = { tag, style: {}, attributes: {}, children: [], removed: false,
      setAttribute(key, value) { this.attributes[key] = value; },
      append(...children) { this.children.push(...children); },
      remove() { this.removed = true; } };
    if (tag === 'iframe') element.contentWindow = {};
    elements.push(element);
    return element;
  } };
  const pages = {
    overlays: [{ key: 'ask', source: 'ask@1', x: 0, y: 0, width: 10, height: 4, clipped_top: 0, rows: 4, title: 'Ask' }],
    requests: [], accepted: [], document: () => '<p>ask</p>', panels: [],
  };
  const f = await fixture({ pages, document, fetch: async () => jsonResponse({ epoch: 'first' }) });
  const host = await f.mounting;
  const settle = async () => { for (let index = 0; index < 20; index++) await tick(); };
  await settle();
  const iframe = elements.find(element => element.tag === 'iframe');
  const wrap = elements.find(element => element.children.includes(iframe));
  const post = async (data, source = iframe.contentWindow) => {
    const answers = [];
    f.listeners.message({ source, data, ports: [{ postMessage: value => answers.push(value) }] });
    await settle();
    return answers;
  };
  return {
    f, host, iframe, wrap, post, settle, session: f.instances[0],
    send: text => post({ bcodePage: 'send', payload: JSON.stringify(text) }),
    panel: () => pages.panels.filter(panel => !panel.removed).at(-1),
    press: async label => {
      pages.panels.at(-1).children.find(child => child.textContent === label).onclick();
      await settle();
    },
    submissions: () => f.bodies.filter(body => body.includes('submission_id')),
  };
}
const shown = panel => panel.children.map(child => child.textContent);

test('a page proposes a message as text, and only the reader puts it into the composer', async () => {
  const page = await askingPage();
  try {
    // Whatever input the browser saw, a message is never more than a proposal.
    page.f.window.navigator = { userActivation: { isActive: true } };
    assert.deepEqual(await page.send('<b>do it</b>'), [true]);
    const [heading, text] = shown(page.panel());
    assert.match(heading, /Page "Ask" wrote this message.*not sent until you send it/);
    assert.equal(text, '[page ask sent]\n<b>do it</b>');
    assert.equal(page.session.draft, '');

    // A draft is never overwritten, and the proposal stays.
    page.session.draft = 'mine';
    await page.press('Put it into the composer');
    assert.equal(page.session.draft, 'mine');
    assert.match(page.f.errors.at(-1), /holds a draft/);
    assert.ok(page.panel());

    page.session.draft = '';
    await page.press('Put it into the composer');
    assert.equal(page.session.draft, '[page ask sent]\n<b>do it</b>');
    assert.equal(page.panel(), undefined);
    assert.deepEqual(page.submissions(), [], 'nothing was submitted');

    page.session.draft = '';
    await page.send('again');
    await page.press('Discard');
    assert.equal(page.panel(), undefined);
    assert.equal(page.session.draft, '');
    assert.deepEqual(page.submissions(), []);
  } finally { await page.host.dispose(); }
});

test('what a page asks for is bounded, and it cannot ask all the time', async () => {
  const page = await askingPage();
  try {
    page.f.window.navigator = { userActivation: { isActive: false } };
    assert.deepEqual(await page.send('by itself'), [false]);
    assert.equal(page.panel(), undefined);
    page.f.window.navigator = {};
    for (let index = 0; index < 8; index++) assert.deepEqual(await page.send(`${index}`), [true]);
    assert.deepEqual(await page.send('one too many'), [false]);
    assert.deepEqual(await page.send('x'.repeat(16384)), [false]);
    assert.match(shown(page.panel())[0], /7 more waiting/);
    await page.host.dispose();
    assert.equal(page.panel(), undefined);
  } finally { await page.host.dispose(); }
});

test('clicked links are offered to the reader one by one, other addresses are not', async () => {
  const page = await askingPage();
  try {
    for (const href of ['javascript:alert(1)', 'file:///etc/passwd', '/tui/', 7]) {
      await page.post({ bcodePage: 'link', href });
      assert.equal(page.panel(), undefined, String(href));
    }
    await page.post({ bcodePage: 'link', href: 'https://example.com/a?b' });
    const link = page.panel().children.find(child => child.tag === 'a');
    assert.equal(link.textContent, 'https://example.com/a?b');
    assert.equal(link.href, undefined, 'it opens only once the reader could see it');
    assert.equal(link.rel, 'noopener noreferrer');
    // Another request does not take the place of the link that is shown.
    await page.post({ bcodePage: 'link', href: 'mailto:a@example.com' });
    await new Promise(resolve => setTimeout(resolve, 600));
    const same = page.panel().children.find(child => child.tag === 'a');
    assert.equal(same.href, 'https://example.com/a?b');
    assert.equal(same.target, '_blank');
    await page.press('Close');
    const mail = page.panel().children.find(child => child.tag === 'a');
    assert.equal(mail.textContent, 'mailto:a@example.com');
    assert.equal(mail.target, undefined);
    await page.press('Close');
    await page.post({ bcodePage: 'link', href: 'tel:+123' });
    assert.ok(page.panel());
    await page.press('Close');
    assert.equal(page.panel(), undefined);
  } finally { await page.host.dispose(); }
});

test('a frame that loads a second time is dropped and no longer heard', async () => {
  const page = await askingPage();
  try {
    page.iframe.onload();
    assert.deepEqual(await page.send('from the page'), [true]);
    await page.press('Discard');
    const { contentWindow } = page.iframe;
    page.iframe.onload();
    assert.equal(page.iframe.removed, true);
    assert.match(page.wrap.textContent, /closed/);
    const send = { bcodePage: 'send', payload: '"from elsewhere"' };
    assert.deepEqual(await page.post(send, contentWindow), []);
    page.iframe.contentWindow = null;
    assert.deepEqual(await page.post(send, null), [], 'a window that is gone is no frame');
    assert.equal(page.panel(), undefined);
    // The page stays closed when the transcript is painted again.
    const documents = page.f.calls.filter(call => call === 'document:ask').length;
    await page.host.refresh();
    assert.equal(page.f.calls.filter(call => call === 'document:ask').length, documents);
  } finally { await page.host.dispose(); }
});

test('a session that is refused while it is open says so, and a passing failure does not', async () => {
  for (const [envelope, refused] of [
    [{ error: 'session_not_found', message: 'This session is no longer available.' }, true],
    [{ error: 'unauthorized' }, true],
    [{ error: 'session_unavailable', message: 'Try again.' }, false],
    [{ error: 'browser_busy' }, false],
  ]) {
    let reads = 0;
    const seen = [];
    const f = await fixture({
      pollMs: 250, onRefused: error => seen.push([error.code, error.detail]),
      fetch: async () => jsonResponse(reads++ === 0 ? { epoch: 'first' } : { schema_version: 1, ...envelope }),
    });
    const host = await f.mounting;
    while (reads < 2) await new Promise(resolve => setTimeout(resolve, 20));
    await settle();
    await host.dispose();
    assert.deepEqual(seen, refused ? [[envelope.error, envelope.message ?? '']] : []);
  }
});

test('session controls, unknown-slash confirmation, rename intent, and command results wire through host', async () => {
  const controlEvents = [];
  const slashConfirmations = [];
  const renameRequests = [];
  const statuses = [];
  const errors = [];
  const clipboard = [];
  const requests = [];
  let controlsPayload = JSON.stringify({
    title: 'Initial',
    controls: { models: [{ provider_plugin_id: 'fake', model_id: 'm1', display_name: 'M1', current: true, available: true }] },
  });
  let confirmed = false;

  const intents = [];
  const f = await fixture({
    intents,
    capabilities: { writeClipboard: async text => clipboard.push(text) },
    fetch: async (url, init) => {
      const path = new URL(url).pathname;
      requests.push({ path, body: init.body });
      if (path === '/api/session-view/control') {
        return jsonResponse({
          schema_version: 1,
          outcome: { type: 'none' },
          command: { success: true, message: 'Ping ok', clipboard: 'copied-value', needs_terminal: false },
        });
      }
      if (path === '/api/session-view/submit-message') {
        return jsonResponse({ submission_id: ID });
      }
      return jsonResponse({ epoch: 'first' });
    },
  });
  // Extend the mock WASM instance with the new session controls & slash methods.
  const host = await mountBrowserSession({
    wasm: {
      BrowserSession: class extends f.instances[0].constructor {
        session_controls() { this.check(); return controlsPayload; }
        confirm_slash_submission() { this.check(); confirmed = true; return true; }
        dismiss_slash_confirmation() { this.check(); confirmed = false; }
        prepare_control(json) {
          this.check();
          return `{"session_id":"${SESSION}","epoch":"${ID}","revision":1,"action":${json}}`;
        }
        accept_control(actionJson, json) {
          this.check();
          const parsed = JSON.parse(json);
          assert.equal(parsed.schema_version, 1);
        }
      },
    },
    mountInteractiveSurface: ({ isCapturedKey, onInput, onResize }) => {
      f.bridgeCallbacks = { isCapturedKey, onInput, onResize };
      onResize({ width: 720, height: 360, device_pixel_ratio: 1 });
      return { focus() {}, setAccessibility() {}, dispose() {} };
    },
    container: { ownerDocument: { defaultView: { performance: { now: () => 0 }, location: { origin: 'https://ui.example' }, crypto: { randomUUID: () => ID }, setTimeout, clearTimeout } }, append() {}, after() {} },
    canvas: { id: 'canvas-2' },
    sessionId: SESSION,
    token: 'tok',
    pollMs: 60000,
    fetch: async (url, init) => {
      const path = new URL(url).pathname;
      requests.push({ path, body: init.body });
      if (path === '/api/session-view/control') {
        return jsonResponse({
          schema_version: 1,
          outcome: { type: 'none' },
          command: { success: true, message: 'Ping ok', clipboard: 'copied-value', needs_terminal: false },
        });
      }
      if (path === '/api/session-view/submit-message') {
        return jsonResponse({ submission_id: ID });
      }
      return jsonResponse({ epoch: 'first' });
    },
    capabilities: { writeClipboard: async text => clipboard.push(text) },
    onControls: payload => controlEvents.push(payload),
    onSlashConfirm: payload => slashConfirmations.push(payload),
    onOpenRename: payload => renameRequests.push(payload),
    onStatus: message => statuses.push(message),
    onError: message => errors.push(message),
  });
  await (await f.mounting).dispose();
  try {
    assert.equal(controlEvents.length, 1);
    assert.equal(controlEvents[0].title, 'Initial');

    // Run a command control -> clipboard and status message both handled.
    await host.control(JSON.stringify({ type: 'run_command', input: '/ping' }));
    await settle();
    assert.deepEqual(clipboard, ['copied-value']);
    assert.deepEqual(statuses, ['Ping ok']);

    // Unknown slash and open_rename intents route cleanly.
    intents.push({ type: 'confirm_slash', command: '/unknown', text: '/unknown hi' });
    intents.push({ type: 'open_rename', current_title: 'Initial' });
    f.bridgeCallbacks.onInput({ type: 'text', text: '/unknown hi' });
    await settle();
    assert.deepEqual(slashConfirmations, [{ command: '/unknown', text: '/unknown hi' }]);
    assert.deepEqual(renameRequests, [{ currentTitle: 'Initial' }]);
    assert.equal(requests.some(r => r.path === '/api/session-view/submit-message'), false);

    // Captured unsupported shortcut flows through isCapturedKey -> onInput -> onError,
    // while uncaptured browser shortcuts (like Ctrl+V) remain with the browser.
    assert.equal(f.bridgeCallbacks.isCapturedKey({ key: 'k', code: 'KeyK', ctrlKey: true, altKey: false, shiftKey: false, metaKey: false }), true);
    assert.equal(f.bridgeCallbacks.isCapturedKey({ key: 'v', code: 'KeyV', ctrlKey: true, altKey: false, shiftKey: false, metaKey: false }), false);
    intents.push({ type: 'unavailable', message: 'Use the Sessions link to switch or start sessions in the browser.' });
    f.bridgeCallbacks.onInput({ type: 'key', key: 'k', code: 'KeyK', ctrl: true });
    await settle();
    assert.equal(errors.at(-1), 'Use the Sessions link to switch or start sessions in the browser.');

    // Explicit confirmation submits the message.
    await host.confirmSlashSubmission();
    await settle();
    assert.equal(confirmed, true);
    assert.equal(requests.some(r => r.path === '/api/session-view/submit-message'), true);
  } finally {
    await host.dispose();
  }
});
