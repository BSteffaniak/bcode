// Browser platform glue only. Rust/BMUX remains the sole UI/compositor authority.
class ControlOutcomeError extends Error {}

/** An error that the backend answered with: its bounded code and what it says to the reader. */
export class BackendError extends Error {
  constructor({ error, message }) {
    const code = String(error).slice(0, 64);
    super(`backend rejected session request: ${code}`);
    this.code = code;
    this.detail = typeof message === 'string' ? message.slice(0, 512) : '';
  }
}

// One history read answers with at most one 16 MiB canonical event (pages of several events
// stay within 2 MiB); Rust re-checks the bound (`feed::MAX_HISTORY_RESPONSE_BYTES`).
const HISTORY_RESPONSE_LIMIT = 16 * 1024 * 1024 + 64 * 1024;
// Concurrent history reads of one mounted session. Browsers allow about six HTTP/1.1
// connections per origin; with the live long-poll and the snapshot poll this leaves room for
// submissions, controls and artifact reads.
const MAX_HISTORY_READS = 2;
// How often a session is asked for the first time while others keep the backend, and the pause
// between. The backend answers such a request after 4 s; one that is stuck ends after 10 to 20 s.
const FIRST_OBSERVATIONS = 5;
const FIRST_OBSERVATION_PAUSE_MS = 250;
// Input events that wait to be applied. Successive text events merge, so typing does not fill it.
// Pointer and wheel events have a limit of their own and never take the place of a key.
const MAX_INPUTS = 256;
const MAX_POINTER_INPUTS = 64;
const isPositional = ({ event }) => event.type === 'pointer' || event.type === 'wheel';
const isMove = ({ event }) => event.type === 'pointer' && event.action === 'move';
const isHover = input => isMove(input) && !input.event.buttons;

/** Decode only explicitly admitted canonical image bytes; no URL or host access. */
export async function decodeArtifactImage(bytes, contentType, environment = globalThis) {
  if (!(bytes instanceof Uint8Array) || bytes.byteLength === 0 || bytes.byteLength > 128 * 1024
      || !['image/png', 'image/jpeg', 'image/webp'].includes(contentType)
      || typeof environment.createImageBitmap !== 'function' || typeof environment.OffscreenCanvas !== 'function') throw new Error('image decode unavailable');
  // Decode target bounds prevent oversized retained raster allocations. Browser
  // decoder safety remains the platform's responsibility, not a host resource port.
  const bitmap = await environment.createImageBitmap(new Blob([bytes], { type: contentType }), { resizeWidth: 512, resizeQuality: 'high' });
  try {
    if (!Number.isInteger(bitmap.width) || !Number.isInteger(bitmap.height) || bitmap.width < 1 || bitmap.height < 1
        || bitmap.width > 2048 || bitmap.height > 2048 || bitmap.width * bitmap.height > 1024 * 1024) throw new Error('image dimensions exceed budget');
    const canvas = new environment.OffscreenCanvas(bitmap.width, bitmap.height);
    const context = canvas.getContext('2d', { willReadFrequently: true });
    if (!context) throw new Error('image raster unavailable');
    context.drawImage(bitmap, 0, 0);
    const pixels = context.getImageData(0, 0, bitmap.width, bitmap.height).data;
    return { width: bitmap.width, height: bitmap.height, bytes: new Uint8Array(pixels.buffer, pixels.byteOffset, pixels.byteLength) };
  } finally { bitmap.close(); }
}

/** Browser-owned platform dialogs, never a competing BMUX layout or input authority. */
export function createBrowserPlatformPorts({ root, environment = globalThis, signal, onError = () => {} }) {
  if (!root?.ownerDocument) throw new Error('platform dialog root required');
  const document = root.ownerDocument;
  let disposed = false, generation = 0;
  const fail = () => { if (!disposed) onError('Browser platform operation failed. No control or submission was retried.'); };
  function clear() {
    generation++;
    root.replaceChildren();
  }
  function panel(title) {
    if (disposed) throw new Error('platform ports disposed');
    clear();
    const current = generation;
    const dialog = document.createElement('dialog');
    const heading = document.createElement('h2');
    heading.textContent = title;
    dialog.append(heading);
    const close = document.createElement('button');
    close.type = 'button'; close.textContent = 'Close';
    close.addEventListener('click', clear);
    dialog.addEventListener('cancel', event => { event.preventDefault(); clear(); });
    dialog.append(close);
    root.append(dialog);
    dialog.showModal();
    return { dialog, current, live: () => !disposed && current === generation };
  }
  function safeURL(value) {
    const url = new URL(value);
    if (!['https:', 'http:'].includes(url.protocol) || url.username || url.password || url.href.length > 16384) throw new Error('unsafe navigation');
    return url.href;
  }
  function link(dialog, text, href, download = false) {
    const anchor = document.createElement('a');
    anchor.textContent = text; anchor.href = href;
    anchor.rel = 'noopener noreferrer'; anchor.referrerPolicy = 'no-referrer';
    if (download) anchor.download = 'artifact';
    else anchor.target = '_blank';
    dialog.append(anchor);
    return anchor;
  }
  const ports = {
    async navigate(value) {
      const href = safeURL(value);
      const { dialog } = panel('Open external link');
      // An explicit native link remains usable after queued WASM work has lost
      // transient user activation. Never ask window.open to bypass popup policy.
      link(dialog, href, href);
    },
    async writeClipboard(text) {
      if (disposed || typeof text !== 'string' || new TextEncoder().encode(text).byteLength > 65536) throw new Error('invalid clipboard text');
      const current = generation;
      try {
        if (!environment.navigator?.clipboard?.writeText) throw new Error('clipboard unavailable');
        await environment.navigator.clipboard.writeText(text);
      } catch {
        if (disposed || current !== generation) return;
        const { dialog, live } = panel('Copy selection');
        const value = document.createElement('textarea');
        value.value = text; value.readOnly = true;
        value.setAttribute('aria-label', 'Selected text to copy');
        dialog.append(value);
        value.focus(); value.select();
        const copy = document.createElement('button');
        copy.type = 'button'; copy.textContent = 'Copy';
        copy.addEventListener('click', () => {
          if (!live()) return;
          value.focus(); value.select();
          // A user gesture retry for Clipboard API; manual selection stays
          // available on insecure origins or browsers without clipboard access.
          void Promise.resolve().then(() => environment.navigator?.clipboard?.writeText(text)).catch(fail);
        });
        dialog.append(copy);
      }
    },
    async consumeArtifact({ bytes, contentType, downloadURL, downloadUnavailable, readNext, presentation = 'view', json }) {
      if (!(bytes instanceof Uint8Array) || bytes.byteLength > 128 * 1024 || typeof json !== 'string') throw new Error('invalid artifact content');
      const { dialog, live } = panel('Canonical artifact');
      if (downloadURL) {
        const url = new URL(downloadURL);
        if (url.origin !== environment.location.origin || url.pathname !== '/api/session-view/artifact/download'
            || url.username || url.password || url.hash) throw new Error('unsafe artifact download');
        link(dialog, 'Download complete artifact', url.href, true);
        const caveat = document.createElement('p');
        caveat.textContent = 'Download is limited to finalized artifacts up to 64 MiB. If the artifact changes or authorization expires, the host returns a JSON error instead of artifact bytes.';
        dialog.append(caveat);
      }
      if (downloadUnavailable) {
        const warning = document.createElement('p');
        warning.setAttribute('role', 'status');
        warning.textContent = downloadUnavailable;
        dialog.append(warning);
      }
      const description = document.createElement('p');
      const preview = document.createElement('pre');
      preview.setAttribute('aria-label', 'Artifact range preview');
      dialog.append(description, preview);
      function show(range) {
        if (!live()) return;
        // textContent only: HTML, SVG and scripts never become active documents.
        const metadata = JSON.parse(range.json);
        description.textContent = `Byte range: ${range.bytes.byteLength} bytes. Media type: ${range.contentType ?? 'unknown'}.`;
        preview.textContent = new TextDecoder().decode(range.bytes);
        return metadata;
      }
      show({ bytes, contentType, json });
      if (readNext) {
        const next = document.createElement('button');
        next.type = 'button'; next.textContent = 'Read next range';
        next.addEventListener('click', () => {
          if (!live() || next.disabled) return;
          next.disabled = true;
          void readNext().then(range => {
            if (!live()) return;
            if (range) { show(range); next.disabled = false; }
            else next.textContent = 'End of artifact';
          }).catch(() => { if (live()) { next.disabled = false; fail(); } });
        });
        dialog.append(next);
      }
      if (presentation === 'download') description.textContent += ' Choose Download complete artifact to save the original bytes.';
    },
    dispose() {
      if (disposed) return;
      disposed = true; clear();
      signal?.removeEventListener('abort', ports.dispose);
    },
  };
  signal?.addEventListener('abort', ports.dispose, { once: true });
  if (signal?.aborted) ports.dispose();
  return ports;
}

/** Passive accessibility mirror of committed BMUX regions, never an input authority. */
export function commitSemanticRegions(root, regions) {
  if (!root || !Array.isArray(regions) || regions.length > 256) throw new Error('invalid semantic mirror');
  const ids = new Set();
  const nodes = regions.map(region => {
    if (!region || typeof region.id !== 'string' || region.id.length > 1024 || ids.has(region.id)
        || typeof region.role !== 'string' || region.role.length > 128
        || !region.area || !['x', 'y', 'width', 'height'].every(key => Number.isInteger(region.area[key]) && region.area[key] >= 0)
        || region.area.width === 0 || region.area.height === 0) throw new Error('invalid committed semantic region');
    ids.add(region.id);
    for (const key of ['label', 'description', 'text']) {
      if (region[key] != null && (typeof region[key] !== 'string' || region[key].length > 16384)) throw new Error('invalid semantic text');
    }
    const node = root.ownerDocument.createElement('div');
    node.dataset.regionId = region.id;
    // No synthetic click handlers or guessed hit coordinates. Keyboard input
    // continues through the bridge and its committed modal focus policy.
    node.setAttribute('role', 'group');
    node.setAttribute('aria-roledescription', region.role);
    if (region.label) node.setAttribute('aria-label', region.label);
    if (region.description) node.setAttribute('aria-description', region.description);
    if (region.disabled) node.setAttribute('aria-disabled', 'true');
    if (region.focused) node.setAttribute('aria-current', 'true');
    node.textContent = region.text ?? '';
    return node;
  });
  // Validate every region before replacing the last committed mirror.
  root.replaceChildren(...nodes);
}

export async function readBounded(response, limit, signal) {
  if (!response.ok) {
    void response.body?.cancel().catch(() => {});
    throw new Error('session request failed');
  }
  const declared = response.headers.get('content-length');
  if (declared !== null && (!/^\d+$/.test(declared) || Number(declared) > limit)) {
    void response.body?.cancel().catch(() => {});
    throw new Error('session response too large');
  }
  if (!response.body?.getReader) throw new Error('streaming response required');
  const reader = response.body.getReader();
  const decoder = new TextDecoder('utf-8', { fatal: true });
  let bytes = 0, reads = 0;
  const chunks = [];
  let rejectAbort;
  const aborted = new Promise((_, reject) => { rejectAbort = reject; });
  const abort = () => {
    rejectAbort(new Error('request aborted'));
    void reader.cancel().catch(() => {});
  };
  signal?.addEventListener('abort', abort, { once: true });
  try {
    if (signal?.aborted) throw new Error('request aborted');
    while (true) {
      const { done, value } = await Promise.race([reader.read(), aborted]);
      if (signal?.aborted) throw new Error('request aborted');
      if (done) break;
      if (++reads > 32768) throw new Error('session response chunk budget exceeded');
      bytes += value.byteLength;
      if (bytes > limit) throw new Error('session response too large');
      chunks.push(decoder.decode(value, { stream: true }));
    }
    chunks.push(decoder.decode());
    return chunks.join('');
  } catch (error) {
    void reader.cancel().catch(() => {});
    throw error;
  } finally {
    signal?.removeEventListener('abort', abort);
    // A non-cooperative transport may still have a pending read after abort.
    try { reader.releaseLock(); } catch { /* cancellation owns the remaining read */ }
  }
}

// No implicit cross-origin token forwarding. Static embedding requires explicit
// backend origin and exact allowlist consent, HTTPS except loopback development.
export function backendBase(origin, location, allowedOrigins = []) {
  const base = new URL(origin ?? location.origin);
  if (base.username || base.password || base.search || base.hash || base.pathname !== '/') {
    throw new Error('backend must be an origin');
  }
  if (!['http:', 'https:'].includes(base.protocol)) throw new Error('invalid backend protocol');
  if (base.protocol === 'http:' && !['localhost', '127.0.0.1', '[::1]'].includes(base.hostname)) {
    throw new Error('insecure backend origin');
  }
  if (base.origin !== location.origin && !allowedOrigins.includes(base.origin)) {
    throw new Error('backend origin requires explicit allowlist');
  }
  return base;
}

function artifactPosition(json) {
  // Preserve canonical u64 lexemes without rounding through JS Number. Matching
  // complete strings first prevents numeric-looking text from becoming metadata.
  const exact = JSON.parse(json.replace(/"(?:\\.|[^"\\])*"|(-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)/g,
    (token, number) => number === undefined ? token : `"${number}"`));
  const original = JSON.parse(json);
  function integer(key) {
    if (typeof original[key] !== 'number' || !Number.isInteger(original[key]) || original[key] < 0
        || typeof exact[key] !== 'string' || !/^\d{1,20}$/.test(exact[key])) throw new Error('invalid artifact position');
    const value = BigInt(exact[key]);
    if (value > 18446744073709551615n) throw new Error('invalid artifact position');
    return value;
  }
  return { offset: integer('offset'), total: integer('total_bytes'), revision: exact.reference_revision, artifactId: exact.artifact_id };
}

/**
 * Mount actual Rust/BMUX UI. recoveryState is caller-owned, in-memory state only;
 * WASM export_recovery/restore_recovery must exclude observations and geometry.
 * No credentials, durable resume claims, storage or alternative UI live here.
 */
export async function mountBrowserSession({
  wasm, mountInteractiveSurface, container, canvas, sessionId, token,
  backendOrigin, allowedBackendOrigins = [], cellWidth = 9, cellHeight = 18,
  fetch: fetchImpl = globalThis.fetch, pollMs = 1000, requestTimeoutMs = 15000, liveTimeoutMs = 30000,
  bindings = {}, recoveryState = {}, signal, capabilities = {}, onError = () => {}, onBackendResult = () => {},
  onState = () => {}, onSemantics = () => {}, onRefused = () => {},
  onControls = () => {}, onSlashConfirm = () => {}, onOpenRename = () => {}, onStatus = () => {},
}) {
  if (!wasm?.BrowserSession || typeof mountInteractiveSurface !== 'function') {
    throw new Error('initialized WASM and BMUX input bridge required');
  }
  if (!/^[\da-f]{8}-(?:[\da-f]{4}-){3}[\da-f]{12}$/i.test(sessionId) || !token || token.length > 4096) {
    throw new Error('explicit session and launch token required');
  }
  if (![cellWidth, cellHeight, pollMs, requestTimeoutMs, liveTimeoutMs].every(Number.isFinite)
      || cellWidth < 1 || cellHeight < 1 || requestTimeoutMs < 1 || requestTimeoutMs > 60000
      || liveTimeoutMs < 1 || liveTimeoutMs > 120000) {
    throw new Error('invalid browser session limits');
  }
  if (signal?.aborted) throw new Error('session mount aborted');
  const window = container.ownerDocument.defaultView;
  const base = backendBase(backendOrigin, window.location, allowedBackendOrigins);
  if (!canvas.id) throw new Error('canvas identity required');
  const controller = new AbortController();
  let disposed = false, timer, bridge, rust, disposal, recoveryReady = false;
  let queue = Promise.resolve(), queued = 0;
  // Input that waits for its turn, oldest first. `inputHolds` counts the operations whose
  // outcome decides what the next input means; it is held until they end.
  const inputs = [];
  let inputQueued = false, inputHolds = 1;
  // What owned the input in the last committed frame (opaque to JS): input is applied to what
  // the reader saw when it was made, never to a dialog that took its place since.
  let inputContext;
  // What was selected in that frame, for the browser's copy and cut commands.
  let selection;
  let columns = 0, rows = 0, lastSize;
  let painted = false, paintGeneration = 0, observationGeneration = 0, geometryGeneration = 0;
  let visualWork = null, visualDiscoveryQueued = false, visualBurst = 0;
  // Transcript feed: engine history reads in flight (Rust claims them), the deadline timer
  // and the live long-poll loop.
  const historyReads = new Set();
  let historyPumpQueued = false, deadlineTimer, liveBackoff = 0;
  function visualNow() { return BigInt(Math.floor(window.performance.now())); }
  function releaseVisual(work) {
    if (!work || work.settled || rust !== work.rust) return;
    try { rust.fail_visual_artifact(work.claim, visualNow()); }
    finally { work.settled = true; }
  }
  // Rust selects references and continuation ranges. JS retains only one opaque
  // canonical request/response in flight; producer bytes never enter JS paint.
  function scheduleVisualArtifact() {
    // Artifacts are named by an observation: there is nothing to ask for before the first.
    if (disposed || observationGeneration === 0 || visualWork || visualDiscoveryQueued || !painted || visualBurst >= 16
        || typeof rust.next_visual_artifact !== 'function') return;
    visualDiscoveryQueued = true;
    void enqueue(() => {
      visualDiscoveryQueued = false;
      if (disposed || visualWork || !painted) return;
      if (typeof rust.accept_visual_artifact_claim !== 'function' || typeof rust.fail_visual_artifact !== 'function') throw new Error('visual artifact port unavailable');
      const json = rust.next_visual_artifact(visualNow());
      if (json == null) return;
      if (typeof json !== 'string' || new TextEncoder().encode(json).byteLength > 128 * 1024) throw new Error('invalid visual artifact discovery');
      const lease = JSON.parse(json);
      if (!lease || typeof lease.claim !== 'string' || lease.claim.length === 0 || lease.claim.length > 128) throw new Error('invalid visual artifact claim');
      const work = { rust, claim: lease.claim, observation: observationGeneration, geometry: geometryGeneration, settled: false };
      if (typeof lease.request_json !== 'string' || new TextEncoder().encode(lease.request_json).byteLength > 65536) {
        releaseVisual(work);
        throw new Error('invalid visual artifact request');
      }
      visualWork = work;
      visualBurst++;
      // Network work is outside the native queue so resize and new canonical
      // observations can invalidate it without waiting for transport completion.
      void request('/api/session-view/artifact', lease.request_json, 512 * 1024).then(response => enqueue(async () => {
        if (disposed || rust !== work.rust || work.observation !== observationGeneration
            || work.geometry !== geometryGeneration) {
          releaseVisual(work);
          return;
        }
        const accepted = rust.accept_visual_artifact_claim(work.claim, response, visualNow());
        work.settled = true;
        if (accepted === true) {
          visualWork = null;
          await present(true);
        }
      })).catch(async error => {
        // Native lease mutation also stays on the serialized queue. Remounted
        // or disposed instances are released before they are freed, never here.
        if (!disposed) await enqueue(() => releaseVisual(work)).catch(() => {});
        report(error);
      }).finally(() => {
        if (visualWork === work) visualWork = null;
        // Rust owns expiry, attempt limits and backoff. A subsequent normal
        // presentation discovers retryable work; failures never spin locally.
      });
    }).catch(() => { visualDiscoveryQueued = false; });
  }
  let controlUncertain = recoveryState.controlUncertain === true;
  let lastControlsJson;
  // The delivery of the submission in flight, which never rejects.
  let submitting = null;
  // Whether a further message waits for it.
  let submissionWaits = false;
  // What became of the messages since the session is being left: all `sent`, one `returned` to the
  // composer, or one `unresolved`, after which no other is sent.
  let delivered = 'sent';
  function publishState() {
    if (disposed) return;
    try {
      onState({ unresolvedSubmission: !submitting && rust.retry_submission() != null, controlUncertain });
    } catch { /* observers cannot change application or queue state */ }
    if (typeof rust?.session_controls === 'function') {
      try {
        const json = rust.session_controls();
        if (typeof json === 'string' && json !== lastControlsJson) {
          lastControlsJson = json;
          onControls(JSON.parse(json));
        }
      } catch { /* observers cannot change application or queue state */ }
    }
  }
  function clearSemantics() {
    try { onSemantics([]); } catch { /* observer */ }
  }
  // Pages render as sandboxed frames over the rows their blocks reserve. Rust owns the
  // geometry (from the presented frame), the documents and the reserved heights; a frame only
  // reports its height, the links clicked in it and its `bcode.send` calls, and Rust ignores a
  // stale report. A page may come from anywhere: what it asks for is shown to the reader.
  const pageFrames = new Map();
  // Page libraries (shared scripts and stylesheets referenced by digest) load before a frame
  // is built: Rust names each bounded artifact range and verifies the bytes; JS only carries
  // requests and responses, one library load per frame at a time.
  const libraryLoads = new Set();
  function loadPageLibraries(key, source) {
    const id = `${key}\u0000${source}`;
    if (libraryLoads.has(id) || typeof rust.page_library_request !== 'function') return;
    libraryLoads.add(id);
    const instance = rust;
    void (async () => {
      let loaded = false;
      for (let ranges = 0; ranges < 512; ranges++) {
        const next = await enqueue(() => (disposed || rust !== instance ? null : rust.page_library_request(key, source)));
        if (typeof next !== 'string') break;
        const response = await request('/api/session-view/artifact', next, 512 * 1024);
        const accepted = await enqueue(() => {
          if (disposed || rust !== instance) return false;
          rust.accept_page_library(key, source, response);
          return true;
        });
        if (!accepted) return;
        loaded = true;
      }
      // Only a completed load builds the frame; a stale frame needs no presentation.
      if (loaded) await enqueue(async () => { if (!disposed && rust === instance) await present(); });
    })().catch(report).finally(() => libraryLoads.delete(id));
  }
  function removePageFrames() {
    for (const frame of pageFrames.values()) {
      if (frame.timer) clearTimeout(frame.timer);
      frame.wrap.remove();
    }
    pageFrames.clear();
  }
  // A streaming page keeps one frame: newer updates are posted to it (the frame's bootstrap
  // swaps them in), at most every STREAM_UPDATE_MS, latest wins.
  const STREAM_UPDATE_MS = 100;
  function streamUpdate(frame, source) {
    frame.pendingSource = source;
    if (frame.timer) return;
    frame.timer = setTimeout(() => {
      frame.timer = null;
      const next = frame.pendingSource;
      if (disposed || frame.left || pageFrames.get(frame.key) !== frame || next === frame.source) return;
      const html = rust.page_stream_html(frame.key, next);
      if (typeof html !== 'string') return;
      frame.source = next;
      frame.iframe.contentWindow?.postMessage({ bcodePage: 'stream', html }, '*');
    }, STREAM_UPDATE_MS);
  }
  function updatePageFrames() {
    if (typeof rust.page_overlays !== 'function') return;
    const json = rust.page_overlays();
    if (typeof json !== 'string' || json.length > 65536) return;
    const overlays = JSON.parse(json);
    if (!Array.isArray(overlays)) return;
    const seen = new Set();
    for (const overlay of overlays.slice(0, 32)) {
      if (typeof overlay.key !== 'string' || typeof overlay.source !== 'string') continue;
      seen.add(overlay.key);
      let frame = pageFrames.get(overlay.key);
      if (frame && frame.streaming && overlay.streaming === true && frame.source !== overlay.source) {
        if (!frame.left) streamUpdate(frame, overlay.source);
      } else if (!frame || frame.source !== overlay.source) {
        frame?.wrap.remove();
        const html = rust.page_document(overlay.key, overlay.source);
        if (typeof html !== 'string') {
          pageFrames.delete(overlay.key);
          loadPageLibraries(overlay.key, overlay.source);
          continue;
        }
        const document = container.ownerDocument;
        const wrap = document.createElement('div');
        wrap.style.cssText = 'position:absolute;overflow:hidden;background:transparent;';
        const iframe = document.createElement('iframe');
        // Scripts run only as the page's Content Security Policy allows; no same-origin access.
        // The page may handle its forms; the policy keeps them from being sent anywhere.
        iframe.setAttribute('sandbox', 'allow-scripts allow-forms');
        iframe.setAttribute('referrerpolicy', 'no-referrer');
        iframe.title = typeof overlay.title === 'string' ? overlay.title : 'Page';
        iframe.style.cssText = 'display:block;border:0;width:100%;background:#fff;';
        const created = {
          wrap, iframe, key: overlay.key, source: overlay.source, title: iframe.title,
          streaming: overlay.streaming === true, timer: null, loaded: false, left: false,
        };
        // A frame loads its page once; whatever loads after that is not the page.
        iframe.onload = () => {
          if (created.loaded) dropFrame(created);
          created.loaded = true;
        };
        iframe.srcdoc = html;
        wrap.append(iframe);
        container.append(wrap);
        frame = created;
        // A completed page keeps the frame it was streamed in until it reports its height.
        const predecessor = typeof overlay.predecessor === 'string' ? pageFrames.get(overlay.predecessor) : null;
        if (predecessor && predecessor.streaming) {
          frame.predecessor = predecessor;
          predecessor.retiring = true;
          wrap.style.visibility = 'hidden';
        }
        pageFrames.set(overlay.key, frame);
      }
      if (frame.predecessor) {
        const old = frame.predecessor.wrap.style;
        old.left = `${overlay.x * cellWidth}px`;
        old.top = `${overlay.y * cellHeight}px`;
      }
      frame.wrap.style.left = `${overlay.x * cellWidth}px`;
      frame.wrap.style.top = `${overlay.y * cellHeight}px`;
      frame.wrap.style.width = `${overlay.width * cellWidth}px`;
      frame.wrap.style.height = `${overlay.height * cellHeight}px`;
      frame.iframe.style.height = `${overlay.rows * cellHeight}px`;
      frame.iframe.style.marginTop = `${-overlay.clipped_top * cellHeight}px`;
    }
    for (const [key, frame] of pageFrames) {
      if (!seen.has(key) && !frame.retiring) {
        if (frame.timer) clearTimeout(frame.timer);
        frame.wrap.remove();
        pageFrames.delete(key);
      }
    }
  }
  // The completed page takes over from the frame it was streamed in.
  function takeOver(frame) {
    const old = frame.predecessor;
    if (!old) return;
    frame.predecessor = null;
    frame.wrap.style.visibility = '';
    if (old.timer) clearTimeout(old.timer);
    old.wrap.remove();
    if (pageFrames.get(old.key) === old) pageFrames.delete(old.key);
  }
  // `frame` no longer holds its page. The block keeps its place, without the frame.
  function dropFrame(frame) {
    frame.left = true;
    if (frame.timer) clearTimeout(frame.timer);
    frame.timer = null;
    frame.iframe.remove();
    frame.wrap.style.background = '#161a20';
    frame.wrap.style.color = '#e0e4ec';
    frame.wrap.textContent = 'This page left its document, so it was closed.';
    takeOver(frame);
  }
  // What pages ask for, oldest first: a message for the session, or a link to open. The panel
  // stands outside the surface that holds the pages, shows plain text and takes no focus. It
  // sends nothing: a message only goes to the empty composer, where the reader submits it.
  const MAX_ASKED = 8;
  const LINK_DELAY_MS = 500;
  const asked = [];
  let askedPanel = null;
  function showAsked() {
    askedPanel?.remove();
    askedPanel = null;
    const next = asked[0];
    if (disposed || !next) return;
    const document = container.ownerDocument;
    const panel = document.createElement('section');
    panel.setAttribute('role', 'region');
    panel.setAttribute('aria-label', 'Request of a page');
    panel.style.cssText = 'padding:.5rem;font:14px monospace;background:#161a20;color:#e0e4ec;';
    const heading = document.createElement('p');
    heading.style.cssText = 'margin:0 0 .5rem;overflow-wrap:anywhere;';
    const more = asked.length > 1 ? ` (${asked.length - 1} more waiting)` : '';
    const done = () => { if (asked[0] === next) asked.shift(); showAsked(); };
    const button = (label, action) => {
      const element = document.createElement('button');
      element.type = 'button';
      element.textContent = label;
      element.onclick = action;
      return element;
    };
    if (next.href) {
      heading.textContent = `A link in page "${next.title}"${more}:`;
      const link = document.createElement('a');
      link.textContent = next.href;
      // Not a link until the reader could see it, so that no click meant for another place opens it.
      setTimeout(() => { link.href = next.href; }, LINK_DELAY_MS);
      if (/^https?:/.test(next.href)) link.target = '_blank';
      link.rel = 'noopener noreferrer';
      link.referrerPolicy = 'no-referrer';
      link.style.cssText = 'color:#9fcaff;overflow-wrap:anywhere;margin-right:1rem;';
      panel.append(heading, link, button('Close', done));
    } else {
      heading.textContent = `Page "${next.title}" wrote this message${more}. It is not sent until you send it.`;
      const text = document.createElement('pre');
      text.textContent = next.text;
      text.style.cssText = 'max-height:30vh;overflow:auto;white-space:pre-wrap;overflow-wrap:anywhere;';
      panel.append(heading, text,
        button('Put it into the composer', () => {
          void enqueue(async () => {
            if (asked[0] !== next) return;
            if (rust.fill_composer(next.text) !== true) {
              onError('The composer holds a draft; send or clear it first.');
              return;
            }
            done();
            await present();
            bridge?.focus();
          }).catch(() => {});
        }),
        button('Discard', done));
    }
    askedPanel = panel;
    container.after(panel);
  }
  function ask(request) {
    if (asked.length >= MAX_ASKED) return false;
    asked.push(request);
    showAsked();
    return true;
  }
  function pageMessage(event) {
    // A removed frame has no window, and its late messages have no source.
    if (disposed || !event.source || !event.data || typeof event.data !== 'object') return;
    let frame;
    for (const candidate of pageFrames.values()) {
      if (!candidate.left && candidate.iframe.contentWindow === event.source) frame = candidate;
    }
    if (!frame) return;
    const { key, source, title } = frame;
    const { bcodePage, height, payload, href } = event.data;
    if (bcodePage === 'height' && Number.isFinite(height)) {
      takeOver(frame);
      const reserved = Math.max(1, Math.min(400, Math.ceil(height / cellHeight)));
      void enqueue(async () => {
        if (!disposed && rust.accept_page_rows(key, source, reserved) === true) await present();
      }).catch(() => {});
      return;
    }
    // This only keeps a page from asking all the time. It says nothing about who asked.
    const quiet = window.navigator?.userActivation?.isActive === false;
    if (bcodePage === 'send') {
      const port = event.ports?.[0];
      if (quiet || typeof payload !== 'string' || payload.length > 16384) {
        port?.postMessage(false);
        return;
      }
      void enqueue(() => {
        const text = rust.page_message(key, source, payload);
        port?.postMessage(typeof text === 'string' && ask({ title, text }));
      }).catch(() => {});
    } else if (bcodePage === 'link' && !quiet && typeof href === 'string' && href.length <= 4096) {
      let url;
      try { url = new URL(href); } catch { return; }
      if (['https:', 'http:', 'mailto:', 'tel:'].includes(url.protocol)) ask({ title, href: url.href });
    }
  }
  if (typeof window.addEventListener === 'function') {
    window.addEventListener('message', pageMessage, { signal: controller.signal });
  }
  async function present(visualContinuation = false) {
    if (!visualContinuation) visualBurst = 0;
    painted = false;
    // Keep the last committed metadata observable while the replacement is
    // staged. Input remains fenced by `painted` until output commits.
    try {
      const committed = await rust.present();
      if (disposed) return;
      if (committed !== true) {
        clearSemantics();
        return;
      }
      paintGeneration++;
      let regions = [];
      if (bridge && typeof rust.accessibility === 'function') {
        const json = rust.accessibility();
        if (typeof json !== 'string' || new TextEncoder().encode(json).byteLength > 65536) throw new Error('accessibility metadata too large');
        const metadata = JSON.parse(json);
        if (typeof metadata.label !== 'string' || typeof metadata.description !== 'string') throw new Error('invalid accessibility metadata');
        if (metadata.regions !== undefined) {
          if (!Array.isArray(metadata.regions) || metadata.regions.length > 256) throw new Error('invalid semantic regions');
          regions = metadata.regions;
        }
        bridge.setAccessibility({ label: metadata.label, description: metadata.description });
      }
      painted = true;
      inputContext = rust.input_context();
      selection = rust.selection();
      updatePageFrames();
      try { onSemantics(regions); } catch { /* observer */ }
      publishState();
      scheduleVisualArtifact();
      scheduleHistoryReads();
      scheduleDeadline();
    } catch (error) {
      painted = false;
      clearSemantics();
      throw error;
    }
  }
  let pendingResize = null, resizeQueued = false;
  const report = error => {
    if (!disposed) {
      try { onError(error instanceof ControlOutcomeError
        ? 'Control outcome may be unknown. Refresh pending state before deciding whether to act again; no automatic retry was sent.'
        : 'Browser session operation failed. Draft and unresolved submission retained; retry or remount may be required.'); } catch { /* observer cannot poison the queue */ }
    }
  };
  function tell(message) {
    if (disposed) return;
    try { onError(message); } catch { /* observer cannot poison the queue */ }
  }
  function exportRecovery() {
    if (typeof rust.export_recovery !== 'function') throw new Error('recovery capability required');
    const value = rust.export_recovery();
    if (typeof value !== 'string' || new TextEncoder().encode(value).byteLength > 256 * 1024) {
      throw new Error('invalid recovery state');
    }
    return value;
  }
  // Keeps the last value when there is no new one. That must not fail the operation it follows,
  // which has happened: it is said once.
  let recoveryStale = false;
  function saveRecovery() {
    try {
      recoveryState.value = exportRecovery();
      recoveryStale = false;
    } catch {
      if (!recoveryStale) tell('The draft cannot be kept for a reconnect. Shorten it to keep it safe.');
      recoveryStale = true;
    }
    publishState();
  }
  function createRust() {
    recoveryReady = false;
    rust = new wasm.BrowserSession(sessionId, canvas.id, 0, 0, cellWidth, cellHeight);
    rust.configure_bindings(JSON.stringify(bindings));
    if (recoveryState.value !== undefined) {
      if (typeof rust.restore_recovery !== 'function') throw new Error('recovery capability required');
      rust.restore_recovery(recoveryState.value);
    }
    recoveryReady = true;
  }
  // One bounded queue: no mutable WASM borrow overlaps another exported call. Every call of Rust
  // goes through it, and nothing in it waits for the network or the platform: input would wait
  // too. `failed` hears of a rejection that the caller does not handle.
  function enqueue(operation, failed = report) {
    if (disposed) return Promise.resolve();
    // The input takes one place at a time and is never refused one.
    if (queued >= 64 && operation !== applyNextInput) { report(); return Promise.reject(new Error('browser input queue full')); }
    queued++;
    const work = queue.then(async () => {
      if (!disposed) {
        try {
          const result = await operation();
          if (!disposed) saveRecovery();
          return result;
        } catch (error) {
          if (!disposed) saveRecovery();
          throw error;
        }
      }
    });
    queue = work.catch(failed).finally(() => { queued--; });
    return work;
  }
  // One step of an operation that also waits for the network. The operation reports its failure.
  const step = operation => enqueue(operation, () => {});
  // Start an operation outside the queue and report its failure.
  function start(operation) {
    const work = (async () => await operation())();
    work.catch(report);
    return work;
  }
  // Operations that run one after another, outside the queue.
  function lane() {
    let tail = Promise.resolve();
    return operation => {
      const work = tail.then(operation);
      tail = work.catch(() => {});
      return work;
    };
  }
  // The backend takes one observation, control or submission of a session at a time and answers
  // others with `browser_busy`. Controls and artifacts must also name its newest observation.
  const exchange = lane();
  const images = lane();
  async function platformWork(operation) {
    if (disposed) throw new Error('session disposed');
    let reject;
    const interrupted = new Promise((_, fail) => { reject = fail; });
    const abort = () => reject(new Error('browser platform operation interrupted'));
    controller.signal.addEventListener('abort', abort, { once: true });
    const deadline = window.setTimeout(abort, requestTimeoutMs);
    try { return await Promise.race([Promise.resolve().then(operation), interrupted]); }
    finally {
      window.clearTimeout(deadline);
      controller.signal.removeEventListener('abort', abort);
    }
  }
  function endpoint(path) {
    const url = new URL(path, base);
    url.searchParams.set('token', token);
    return url;
  }
  // `envelopes`: hand typed error envelopes to Rust as the response instead of throwing
  // (history reads: Rust decides which codes are retried and which degrade the transcript).
  async function request(path, body, responseLimit = 2 * 1024 * 1024, timeoutMs = requestTimeoutMs, envelopes = false) {
    if (disposed) throw new Error('session disposed');
    if (body !== undefined && new TextEncoder().encode(body).byteLength > 65536) throw new Error('request too large');
    const requestController = new AbortController();
    const abort = () => requestController.abort();
    controller.signal.addEventListener('abort', abort, { once: true });
    let rejectAbort;
    const aborted = new Promise((_, reject) => { rejectAbort = reject; });
    const onAbort = () => rejectAbort(new Error('session request interrupted; outcome may be unknown'));
    requestController.signal.addEventListener('abort', onAbort, { once: true });
    const deadline = window.setTimeout(abort, timeoutMs);
    try {
      return await Promise.race([(async () => {
        const response = await fetchImpl(endpoint(path), {
          method: body === undefined ? 'GET' : 'POST',
          headers: body === undefined ? { Accept: 'application/json' } : { Accept: 'application/json', 'Content-Type': 'application/json' },
          body, cache: 'no-store', credentials: 'omit', redirect: 'error', referrerPolicy: 'no-referrer', signal: requestController.signal,
        });
        if (requestController.signal.aborted) {
          void response.body?.cancel().catch(() => {});
          throw new Error('request aborted');
        }
        const json = await readBounded(response, responseLimit, requestController.signal);
        // Inspect only error envelopes; pass original observation/receipt bytes to Rust.
        const envelope = JSON.parse(json);
        if (envelope.error !== undefined && !envelopes) {
          throw new BackendError(envelope);
        }
        return json;
      })(), aborted]);
    } finally {
      window.clearTimeout(deadline);
      controller.signal.removeEventListener('abort', abort);
      requestController.signal.removeEventListener('abort', onAbort);
    }
  }
  function resize(size) {
    const { width, height, device_pixel_ratio: ratio } = size;
    if (![width, height, ratio].every(Number.isFinite) || width < 0 || height < 0 || ratio <= 0) throw new Error('invalid surface size');
    columns = Math.min(1024, Math.floor(width / cellWidth));
    rows = Math.min(128, Math.floor(height / cellHeight));
    const dpr = Math.min(4, Math.max(1, ratio));
    rust.resize(columns, rows, cellWidth * dpr, cellHeight * dpr, `${cellHeight * dpr * 0.8}px monospace`, cellHeight * dpr * 0.8);
    lastSize = size;
  }
  // Returns false when a remount needs the complete policy, which this observation omits. The
  // current instance keeps the input until the complete observation is there.
  async function acceptObservation(json) {
    try { if (rust.accept_snapshot(json) !== false) observationGeneration++; }
    catch (error) {
      if (String(error) !== 'server epoch changed; remount required'
          && String(error) !== 'Error: server epoch changed; remount required') throw error;
      // Never silently discard a draft or pending exact retry during backend restart.
      if (typeof rust.export_recovery !== 'function' || typeof rust.restore_recovery !== 'function') throw error;
      // A fresh instance has no policy installed.
      if (JSON.parse(json).policy === undefined && rust.policy_revision?.() != null) return false;
      recoveryState.value = exportRecovery();
      releaseVisual(visualWork);
      rust.cancel_pointer();
      rust.dispose();
      rust.free();
      rust = undefined;
      createRust();
      if (lastSize) resize(lastSize);
      rust.accept_snapshot(json);
      observationGeneration++;
    }
    await present();
    return true;
  }
  // The policy carries the resolved theme (~160 KB): naming the installed revision lets the
  // backend omit an unchanged policy from every poll.
  const completeSnapshotPath = `/api/session-view/${sessionId}?transcript=omit`;
  function snapshotPath() {
    const path = completeSnapshotPath;
    const revision = typeof rust.policy_revision === 'function' ? rust.policy_revision() : undefined;
    if (revision == null) return path;
    if (typeof revision !== 'string' || revision.length === 0 || revision.length > 128) throw new Error('invalid policy revision');
    return `${path}&policy=${encodeURIComponent(revision)}`;
  }
  const refresh = () => exchange(observe);
  async function firstRefresh() {
    for (let attempt = 1; ; attempt++) {
      try { return await refresh(); }
      catch (error) {
        if (disposed || attempt === FIRST_OBSERVATIONS || error.code !== 'browser_busy') throw error;
      }
      await pause(FIRST_OBSERVATION_PAUSE_MS);
      if (disposed) throw new Error('session mount aborted');
    }
  }
  // Ends early with the session.
  function pause(ms) {
    return new Promise(resolve => {
      const finish = () => { window.clearTimeout(timeout); controller.signal.removeEventListener('abort', finish); resolve(); };
      const timeout = window.setTimeout(finish, ms);
      controller.signal.addEventListener('abort', finish, { once: true });
    });
  }
  // Lets the input made so far apply, and what it sends arrive or fail. An open dialog, which
  // holds the input for its answer, is not waited for.
  async function settleSubmission() {
    delivered = 'sent';
    while (!disposed && (inputQueued || submitting || submissionWaits)) {
      await submitting;
      await step(() => {});
    }
  }
  // Part of an exchange.
  async function observe() {
    // The engine owns the transcript (history pages and live input); the snapshot carries
    // only non-transcript state.
    const accept = json => step(async () => {
      const accepted = await acceptObservation(json);
      publishState();
      return accepted;
    });
    const path = await step(() => snapshotPath());
    if (disposed) return;
    if (await accept(await request(path)) === false) await accept(await request(completeSnapshotPath));
  }
  function notify(type, json) {
    if (!disposed) {
      try { onBackendResult({ type, json }); } catch { /* observer owns its failures */ }
    }
  }
  // Rust claims each bounded history read its engine requests need; JS only transports the
  // opaque body and returns the original bytes. Reads run outside the serialized queue so
  // input, resize and live batches are never blocked behind transport; answers are applied
  // on the queue, and Rust drops claims it superseded.
  function scheduleHistoryReads() {
    if (disposed || historyPumpQueued || typeof rust.next_host_request !== 'function') return;
    historyPumpQueued = true;
    void enqueue(() => {
      historyPumpQueued = false;
      while (!disposed && historyReads.size < MAX_HISTORY_READS) {
        const json = rust.next_host_request();
        if (json == null) return;
        if (typeof json !== 'string' || new TextEncoder().encode(json).byteLength > 128 * 1024) throw new Error('invalid history claim');
        const read = JSON.parse(json);
        if (!read || typeof read.claim !== 'string' || read.claim.length === 0 || read.claim.length > 32
            || read.route !== '/api/session-view/history-page' || typeof read.body !== 'string') throw new Error('invalid history claim');
        const owner = rust;
        historyReads.add(read.claim);
        void request(read.route, read.body, HISTORY_RESPONSE_LIMIT, requestTimeoutMs, true).then(response => enqueue(async () => {
          if (disposed || rust !== owner) return;
          let changed = false;
          // Rust rejects only claims it superseded meanwhile; those are dropped silently.
          try { changed = rust.accept_history_page(read.claim, response) === true; } catch { return; }
          if (changed) await present();
          else scheduleDeadline();
        }), async () => {
          // Rust schedules the retry with backoff; the deadline timer wakes for it.
          if (!disposed && rust === owner) {
            await enqueue(() => { rust.fail_history_page(read.claim); scheduleDeadline(); }).catch(() => {});
          }
        }).catch(() => { /* the queue already reported it */ }).finally(() => {
          historyReads.delete(read.claim);
          scheduleHistoryReads();
        });
      }
    }).catch(() => { historyPumpQueued = false; });
  }
  // Engine timers (motion frames, paced live text, history retries) drive presentation.
  function scheduleDeadline() {
    if (disposed || typeof rust.next_deadline !== 'function') return;
    window.clearTimeout(deadlineTimer);
    deadlineTimer = undefined;
    const wait = rust.next_deadline();
    if (wait == null) return;
    if (typeof wait !== 'number' || !Number.isFinite(wait) || wait < 0) throw new Error('invalid transcript deadline');
    const owner = rust;
    deadlineTimer = window.setTimeout(() => {
      deadlineTimer = undefined;
      void enqueue(async () => {
        if (disposed || rust !== owner) return;
        if (rust.advance() === true) await present();
        else scheduleDeadline();
        scheduleHistoryReads();
      }).catch(() => {});
    }, Math.min(60000, Math.max(0, Math.ceil(wait))));
  }
  // Live input long-poll with the Rust-owned resume cursor. A lost response re-polls the
  // same cursor (exact replay); Rust turns a gap into a tail reload. Failures back off.
  // A hidden tab holds no long-poll: browsers share about six HTTP/1.1 connections per
  // origin across every tab of the launch. Resuming polls with the retained cursor; a cursor
  // the backend no longer retains answers with a gap, which Rust turns into a tail reload.
  const document = container.ownerDocument;
  function whenVisible() {
    if (disposed || document?.visibilityState !== 'hidden' || typeof document.addEventListener !== 'function') return Promise.resolve();
    return new Promise(resolve => {
      const finish = () => {
        document.removeEventListener('visibilitychange', changed);
        controller.signal.removeEventListener('abort', finish);
        resolve();
      };
      const changed = () => { if (document.visibilityState !== 'hidden') finish(); };
      document.addEventListener('visibilitychange', changed);
      controller.signal.addEventListener('abort', finish, { once: true });
    });
  }
  async function liveLoop() {
    while (!disposed && typeof rust?.live_request === 'function') {
      await whenVisible();
      if (disposed) return;
      let owner, body;
      try {
        await enqueue(() => { owner = rust; body = rust.live_request(); });
        if (disposed || typeof body !== 'string') return;
        const json = await request('/api/session-view/live', body, 2 * 1024 * 1024, liveTimeoutMs);
        await enqueue(async () => {
          if (disposed || rust !== owner) return;
          if (rust.accept_live(json) === true) await present();
          else scheduleHistoryReads();
        });
        liveBackoff = 0;
      } catch {
        if (disposed) return;
        liveBackoff = Math.min(8000, Math.max(250, liveBackoff * 2));
        await new Promise(resolve => { window.setTimeout(resolve, liveBackoff); });
      }
    }
  }
  const control = actionJson => exchange(() => deliverControl(actionJson));
  async function deliverControl(actionJson) {
    if (typeof actionJson !== 'string' || new TextEncoder().encode(actionJson).byteLength > 65536
        || typeof rust?.prepare_control !== 'function' || typeof rust.accept_control !== 'function') throw new Error('control capability unavailable');
    if (controlUncertain) throw new ControlOutcomeError('Previous control outcome is unresolved; explicitly acknowledge a refreshed state before acting');
    const body = await step(() => rust.prepare_control(actionJson));
    if (disposed) return;
    let failure;
    let controlResponseJson;
    try {
      const json = await request('/api/session-view/control', body);
      await step(() => rust.accept_control(actionJson, json));
      if (disposed) return;
      controlResponseJson = json;
      notify('control', json);
    } catch (error) {
      controlUncertain = true;
      recoveryState.controlUncertain = true;
      failure = error;
      if (!disposed) {
        await step(publishState);
        try { onError('Control outcome may be unknown. Refresh pending state before deciding whether to act again; no automatic retry was sent.'); } catch { /* observer */ }
      }
    }
    // Controls have no durable retry receipt. Even successful local controller
    // input consumes an observation; get a fresh canonical pending state.
    if (!disposed) {
      try {
        await observe();
        if (!failure && typeof rust?.acknowledge_control === 'function') {
          await step(async () => {
            rust.acknowledge_control();
            await present();
          });
        }
      } catch (error) { failure ??= error; }
    }
    if (!disposed && !failure && typeof controlResponseJson === 'string') {
      try {
        const parsed = JSON.parse(controlResponseJson);
        if (parsed?.command) {
          if (typeof parsed.command.clipboard === 'string' && typeof capabilities.writeClipboard === 'function') {
            await writeClipboard(parsed.command.clipboard);
          }
          if (typeof parsed.command.message === 'string' && parsed.command.message.length > 0) {
            if (parsed.command.success === false) onError(parsed.command.message);
            else onStatus(parsed.command.message);
          }
        } else if (parsed?.outcome?.type === 'context_compacted' && typeof parsed.outcome.message === 'string') {
          onStatus(parsed.outcome.message);
        } else if (parsed?.outcome?.type === 'session_renamed') {
          onStatus('Session renamed.');
        }
      } catch { /* observer */ }
    }
    if (failure) {
      controlUncertain = true;
      recoveryState.controlUncertain = true;
      await step(publishState);
      throw new ControlOutcomeError('Control outcome may be unknown; refresh required', { cause: failure });
    }
  }
  async function readArtifact(itemId, referenceKey, offset = 0n, length = 128 * 1024) {
    if (typeof itemId !== 'string' || typeof referenceKey !== 'string'
        || typeof offset !== 'bigint' || offset < 0n || offset > 18446744073709551615n
        || !Number.isInteger(length) || length < 1 || length > 128 * 1024) throw new Error('invalid artifact request');
    const json = await exchange(async () => {
      const body = await step(() => rust.prepare_artifact(itemId, referenceKey, offset, length));
      return await request('/api/session-view/artifact', body);
    });
    const range = JSON.parse(json);
    if (range.reference_key !== referenceKey || !Array.isArray(range.bytes) || range.bytes.length > length
        || !range.bytes.every(byte => Number.isInteger(byte) && byte >= 0 && byte <= 255)
        || (range.content_type != null && (typeof range.content_type !== 'string' || range.content_type.length > 256))) throw new Error('invalid artifact response');
    // Metadata stays encoded for exact u64 handling; only bounded bytes enter a
    // caller-injected consumer. No server-supplied URL/path is opened by JS.
    const position = artifactPosition(json);
    if (position.offset !== offset || position.offset + BigInt(range.bytes.length) > position.total) throw new Error('invalid artifact range');
    return { json, bytes: Uint8Array.from(range.bytes), contentType: range.content_type };
  }
  async function consumeArtifact(intent) {
    if (typeof capabilities.consumeArtifact !== 'function' || ![undefined, 'view', 'download'].includes(intent.presentation)) throw new Error('artifact consumer unavailable');
    const itemId = intent.item_id, referenceKey = intent.reference_key;
    const whole = () => rust.prepare_artifact(itemId, referenceKey, 0n, 128 * 1024);
    // What the view shows, without the observation: that one moves on while the assistant answers.
    const shown = () => {
      const { revision, ...identity } = JSON.parse(whole());
      return JSON.stringify(identity);
    };
    const fence = await step(shown);
    const current = async () => !disposed && fence === await step(shown);
    const first = await readArtifact(itemId, referenceKey);
    if (!await current()) return;
    const identity = artifactPosition(first.json);
    let offset = BigInt(first.bytes.length);
    let pending = false;
    const download = endpoint('/api/session-view/artifact/download');
    download.searchParams.set('request', await step(whole));
    const metadata = JSON.parse(first.json);
    const downloadUnavailable = identity.total > 64n * 1024n * 1024n
      ? 'Complete download exceeds the 64 MiB browser host budget. Incremental viewing remains available.'
      : metadata.finalized !== true || metadata.complete === false
        ? 'Complete download requires a finalized, complete artifact. Incremental viewing remains available.' : undefined;
    await platformWork(() => capabilities.consumeArtifact({ itemId, referenceKey, ...first, presentation: intent.presentation,
      downloadURL: downloadUnavailable ? undefined : download.href, downloadUnavailable,
      readNext: async () => {
        if (disposed || pending) throw new Error('artifact view expired');
        if (offset >= identity.total) return null;
        pending = true;
        try {
          if (!await current()) throw new Error('artifact view expired');
          const range = await readArtifact(itemId, referenceKey, offset);
          const currentPosition = artifactPosition(range.json);
          if (!await current() || currentPosition.total !== identity.total
              || currentPosition.artifactId !== identity.artifactId || currentPosition.revision !== identity.revision
              || range.contentType !== first.contentType || range.bytes.length === 0) throw new Error('artifact changed');
          offset += BigInt(range.bytes.length);
          return range;
        } finally { pending = false; }
      },
    }));
  }
  // Rust keeps the identity of one image at a time and refuses pixels that no longer match it.
  const showArtifactImage = (itemId, referenceKey) => images(async () => {
    let owner, geometry;
    await step(() => {
      if (typeof rust.prepare_image !== 'function' || typeof rust.accept_image !== 'function'
          || !rust.prepare_image(itemId, referenceKey)) throw new Error('image reference unavailable');
      owner = rust;
      geometry = geometryGeneration;
    });
    const current = () => !disposed && rust === owner && geometry === geometryGeneration;
    const range = await readArtifact(itemId, referenceKey);
    const metadata = JSON.parse(range.json);
    if (metadata.offset !== 0 || metadata.total_bytes !== range.bytes.byteLength || metadata.total_bytes > 128 * 1024) throw new Error('incomplete artifact image');
    if (!current()) return false;
    const decoded = await platformWork(() => decodeArtifactImage(range.bytes, range.contentType));
    return await step(async () => {
      if (!current()) return false;
      const accepted = rust.accept_image(decoded.bytes, decoded.width, decoded.height);
      if (accepted) await present();
      return accepted;
    }) ?? false;
  });
  function takeIntents() {
    if (typeof rust.take_intents !== 'function') return [];
    const json = rust.take_intents();
    // An action within the request limit is encoded once more here, which can double it.
    if (typeof json !== 'string' || new TextEncoder().encode(json).byteLength > 256 * 1024) throw new Error('invalid host intents');
    const intents = JSON.parse(json);
    if (!Array.isArray(intents) || intents.length > 16) throw new Error('invalid host intents');
    return intents;
  }
  function startIntents() {
    for (const intent of takeIntents()) start(() => dispatchIntent(intent));
  }
  async function dispatchIntent(intent) {
    switch (intent.type) {
      case 'unavailable':
        if (typeof intent.message !== 'string' || intent.message.length > 1024) throw new Error('invalid availability message');
        if (intent.unsent === true && delivered === 'sent') delivered = 'returned';
        try { onError(intent.message); } catch { /* observer */ }
        break;
      case 'confirm_slash':
        if (typeof intent.command !== 'string' || typeof intent.text !== 'string') throw new Error('invalid slash confirmation');
        if (delivered === 'sent') delivered = 'returned';
        try { onSlashConfirm({ command: intent.command, text: intent.text }); } catch { /* observer */ }
        break;
      case 'open_rename':
        if (typeof intent.current_title !== 'string') throw new Error('invalid rename intent');
        try { onOpenRename({ currentTitle: intent.current_title }); } catch { /* observer */ }
        break;
      case 'producer':
      case 'control':
        if (typeof intent.action_json !== 'string') throw new Error('invalid control intent');
        // The answer decides what the dialog takes next, so the input after it waits.
        if (['permission', 'permission_batch', 'interaction'].includes(JSON.parse(intent.action_json).type)) {
          await holdInput(() => control(intent.action_json));
        } else await control(intent.action_json);
        break;
      case 'navigate': {
        if (typeof capabilities.navigate !== 'function' || typeof intent.url !== 'string') throw new Error('navigation capability unavailable');
        const url = new URL(intent.url);
        if (!['https:', 'http:'].includes(url.protocol) || url.username || url.password) throw new Error('unsafe navigation');
        await platformWork(() => capabilities.navigate(url.href)); break;
      }
      case 'image': await showArtifactImage(intent.item_id, intent.reference_key); break;
      case 'artifact': await consumeArtifact(intent); break;
      case 'clipboard':
        if (typeof intent.text !== 'string') throw new Error('clipboard capability unavailable');
        await writeClipboard(intent.text); break;
      default: throw new Error('unsupported host intent');
    }
  }
  async function writeClipboard(text) {
    if (typeof capabilities.writeClipboard !== 'function') throw new Error('clipboard capability unavailable');
    await platformWork(() => capabilities.writeClipboard(text));
  }
  async function holdInput(operation) {
    inputHolds++;
    try { return await operation(); }
    finally { inputHolds--; pumpInput(); }
  }
  // Runs in the queue. The draft leaves the composer as it is sent, so that what is typed next
  // belongs to the next message; it returns when the submission fails.
  function beginSubmission() {
    if (rust.retry_submission() != null) {
      delivered = 'unresolved';
      throw new Error('unresolved submission requires explicit exact retry');
    }
    rust.prepare_submission(window.crypto.randomUUID());
    rust.detach_draft();
    // Retain the exact operation before transport begins, even on an ambiguous failure.
    saveRecovery();
    start(deliverSubmission);
  }
  // `submitting` resolves to whether the message was refused for good and is a draft again.
  function deliverSubmission() {
    const delivery = exchange(async () => {
      try {
        let [body, prepare] = await step(() => [rust.retry_submission(), rust.submission_needs_preparation()]) ?? [];
        // Preparation is read-only. Persist its exact target/attempt before native delivery.
        if (prepare) {
          let prepared, refusal;
          try { prepared = await request('/api/session-view/prepare-submission', body); }
          catch (error) {
            if (typeof error.code !== 'string') throw error;
            refusal = error;
          }
          body = await step(() => {
            // Rust knows which refusals another try cannot change.
            const returned = refusal ? rust.refuse_submission_preparation(refusal.code)
              : !rust.accept_submission_preparation(prepared);
            saveRecovery();
            if (!returned) {
              if (refusal) throw refusal;
              return rust.retry_submission();
            }
            startIntents();
            return null;
          });
          if (body === null) return true;
        }
        const json = await request('/api/session-view/submit-message', body);
        return await step(() => {
          if (rust.settle_submission(json)) return false;
          saveRecovery();
          startIntents();
          return true;
        }) ?? false;
      } catch (error) {
        await step(() => rust.restore_draft()).catch(() => {});
        throw error;
      }
    });
    submitting = delivery.then(returned => returned ? 'returned' : 'sent', () => 'unresolved').then(async outcome => {
      submitting = null;
      if (outcome !== 'sent') delivered = outcome;
      await step(() => present()).catch(report);
      return outcome === 'returned';
    });
    return delivery.then(refresh);
  }
  async function retrySubmission() {
    while (submitting) await submitting;
    if (await step(() => rust.retry_submission()) == null) {
      if (!disposed) throw new Error('no unresolved submission');
      return;
    }
    if (submitting) return retrySubmission();
    await deliverSubmission();
  }
  function pushInput(input) {
    const { event } = input;
    if (isPositional(input)) {
      // Only the newest position of a pointer counts.
      const superseded = isHover(input) ? inputs.findIndex(isHover)
        : isMove(input) && inputs.length > 0 && isMove(inputs.at(-1)) && inputs.at(-1).event.buttons === event.buttons
          ? inputs.length - 1 : -1;
      if (superseded >= 0) inputs.splice(superseded, 1);
      if (inputs.filter(isPositional).length >= MAX_POINTER_INPUTS) {
        // Half a gesture is worse than none.
        const others = inputs.filter(waiting => !isPositional(waiting));
        inputs.splice(0, inputs.length, ...others);
        input.event = { type: 'pointer', action: 'cancel', x: 0, y: 0, button: 0, buttons: 0 };
      }
      inputs.push(input);
    } else {
      const last = inputs.findLast(waiting => !isHover(waiting));
      if (event.type === 'text' && last?.event.type === 'text' && last.context === input.context
          && last.event.text.length + event.text.length <= 4096) {
        last.event = { type: 'text', text: last.event.text + event.text };
      } else if (event.type === 'focus'
          || inputs.filter(waiting => !isPositional(waiting)).length < MAX_INPUTS) inputs.push(input);
      else { tell('Too much input is waiting, so the last of it was dropped.'); return; }
    }
    pumpInput();
  }
  // Apply waiting input in order. What carries no position shares a frame, so that a held key
  // stops when it is released, however slow the frames are.
  function pumpInput() {
    if (disposed || inputQueued || inputHolds > 0 || inputs.length === 0) return;
    inputQueued = true;
    void enqueue(applyNextInput).catch(() => {}).finally(() => { inputQueued = false; pumpInput(); });
  }
  async function applyNextInput() {
    const work = [];
    let applied = false;
    try {
      while (inputHolds === 0 && inputs.length > 0 && !(applied && isPositional(inputs[0]))) {
        const input = inputs.shift(), positional = isPositional(input);
        // A queued coordinate belongs only to the output it was mapped against. Everything else
        // carries no position and is never stale.
        if (positional && (!painted || input.paint !== paintGeneration)) {
          rust.cancel_pointer();
          continue;
        }
        applied = true;
        const submitRequested = input.event.type === 'cut' ? rust.delete_selection(input.context)
          : rust.input(JSON.stringify(input.event), input.context);
        if (submitRequested) {
          if (submitting) {
            // The composer sends one message at a time: this one waits for the last, and the
            // input after it waits with it, so that it does not enter this message.
            const last = submitting;
            submissionWaits = true;
            start(() => holdInput(async () => {
              try {
                // A message that came back is in the composer with this one, to be shortened.
                // The draft may also be gone: a retry sent the one that Enter was pressed for.
                if (!await last) await step(() => {
                  if (rust.admit_submission()) beginSubmission();
                  startIntents();
                });
              } finally { submissionWaits = false; }
            }));
          } else beginSubmission();
        }
        const clipboard = rust.take_clipboard();
        if (clipboard != null) work.push(() => writeClipboard(clipboard));
        for (const intent of takeIntents()) work.push(() => dispatchIntent(intent));
        // What an intent does decides what the next input means.
        if (positional || submitRequested || work.length > 0) break;
      }
    } finally {
      // Rust counts on what it asked for, so it happens even when the frame fails.
      try { if (applied) await present(); }
      finally { if (!disposed) for (const operation of work) start(operation); }
    }
  }
  // The canvas has no native selection: answer the browser's copy and cut from Rust's, at once,
  // because the clipboard belongs to the page only during the event.
  function copySelection(event) {
    if (disposed || selection == null || !event.clipboardData) return;
    const { text, editable } = JSON.parse(selection);
    const cut = event.type === 'cut';
    // Input that still waits may change what is selected: cut nothing rather than something else.
    if (cut && (!editable || inputQueued || inputs.length > 0)) return;
    event.clipboardData.setData('text/plain', text);
    event.preventDefault();
    if (cut) pushInput({ event: { type: 'cut' }, context: inputContext, paint: paintGeneration });
  }
  async function dispose() {
    if (disposal) return disposal;
    disposed = true;
    painted = false;
    clearSemantics();
    removePageFrames();
    askedPanel?.remove();
    const retiringVisualWork = visualWork;
    controller.abort();
    signal?.removeEventListener('abort', externalAbort);
    window.clearTimeout(timer);
    window.clearTimeout(deadlineTimer);
    bridge?.dispose();
    try { capabilities.dispose?.(); } catch { /* platform cleanup cannot retain Rust */ }
    disposal = (async () => {
      await queue;
      if (rust) {
        try { releaseVisual(retiringVisualWork); if (recoveryReady) saveRecovery(); }
        finally {
          try { rust.cancel_pointer(); rust.dispose(); }
          finally { rust.free(); rust = undefined; }
        }
      }
    })();
    return disposal;
  }
  const externalAbort = () => { void dispose().catch(() => {}); };
  function schedule() {
    if (disposed) return;
    timer = window.setTimeout(() => {
      void start(refresh).catch(error => {
        // Deleted, taken over or damaged meanwhile, or the launch ended. `session_unavailable` may
        // pass, and other codes are about one request.
        if (!disposed && error instanceof BackendError && (error.code === 'unauthorized'
            || (error.detail && error.code !== 'session_unavailable'))) onRefused(error);
      }).finally(schedule);
    }, Math.max(250, pollMs));
  }
  try {
    createRust();
    bridge = mountInteractiveSurface({
      container, canvas,
      // Rust knows the effective keymap: a combination it has no command for stays with the
      // browser, which pastes, copies and reloads as in any page.
      isCapturedKey: event => !disposed && typeof event.key === 'string' && event.key.length <= 64
        && rust.captures_key(JSON.stringify({ type: 'key', key: event.key, code: event.code ?? '',
          ctrl: Boolean(event.ctrlKey), alt: Boolean(event.altKey), shift: Boolean(event.shiftKey), meta: Boolean(event.metaKey) }), inputContext),
      mapPoint: ({ x, y }) => !disposed && painted && x >= 0 && y >= 0 && x < columns * cellWidth && y < rows * cellHeight
        ? { x: x / cellWidth, y: y / cellHeight } : null,
      onInput: event => {
        if (disposed) return;
        if (new TextEncoder().encode(JSON.stringify(event)).byteLength > 65536) {
          tell('The text is too long to insert at once (64 KiB), so it was not inserted.');
          return;
        }
        pushInput({ event, context: inputContext, paint: paintGeneration });
      },
      onResize: size => {
        if (disposed) return;
        geometryGeneration++;
        // The bridge may already have resized the Canvas backing store. Until
        // the queued Rust repaint commits, no old hit region remains visible.
        painted = false;
        clearSemantics();
        pendingResize = size;
        if (resizeQueued) return;
        resizeQueued = true;
        void enqueue(async () => {
          resizeQueued = false;
          const size = pendingResize;
          pendingResize = null;
          resize(size);
          await present();
        }).catch(() => { resizeQueued = false; });
      },
    });
    bridge.setAccessibility({ label: 'Bcode session', description: '' });
    for (const type of ['copy', 'cut']) container.addEventListener?.(type, copySelection, { signal: controller.signal });
    signal?.addEventListener('abort', externalAbort, { once: true });
    if (signal?.aborted) throw new Error('session mount aborted');
    await start(firstRefresh);
    if (disposed) throw new Error('session mount aborted');
    inputHolds--;
    pumpInput();
    schedule();
    void liveLoop();
  } catch (error) {
    try { await dispose(); }
    catch (cleanupError) {
      throw new AggregateError([error, cleanupError], 'Browser initialization and cleanup failed');
    }
    throw new Error('Browser session initialization failed', { cause: error });
  }
  return {
    showArtifactImage: (itemId, referenceKey) => start(() => showArtifactImage(itemId, referenceKey)),
    readArtifact: (itemId, referenceKey, offset, length) => start(() => readArtifact(itemId, referenceKey, offset, length)),
    focus: () => { if (!disposed) bridge.focus(); },
    retrySubmission: () => start(async () => { if (!disposed) await retrySubmission(); }),
    acknowledgeControl: () => start(() => exchange(async () => {
      if (disposed) return;
      // An explicit user gesture acknowledges ambiguity, never replays it.
      await observe();
      await step(async () => {
        if (typeof rust.acknowledge_control === 'function') rust.acknowledge_control();
        controlUncertain = false;
        recoveryState.controlUncertain = false;
        await present();
        publishState();
      });
    })),
    // After the input made so far, and after the submission or control it started.
    refresh: () => start(async () => {
      while (inputQueued && !disposed) await step(() => {});
      if (!disposed) await refresh();
    }),
    control: actionJson => start(() => control(actionJson)),
    confirmSlashSubmission: () => start(async () => {
      if (disposed) return;
      await step(async () => {
        if (typeof rust?.confirm_slash_submission !== 'function') return;
        if (rust.confirm_slash_submission() === true) {
          beginSubmission();
          await present();
        }
        startIntents();
      });
    }),
    dismissSlashConfirmation: () => start(async () => {
      if (disposed) return;
      await step(() => {
        if (typeof rust?.dismiss_slash_confirmation === 'function') rust.dismiss_slash_confirmation();
      });
    }),
    /**
     * Wait at most `ms` for the input made so far and the message it sends. Never rejects. Resolves
     * to `returned` when that message was refused and is a draft again, to `unkept` when that draft
     * is too long to keep as it is, to `unresolved` when the message failed, is still on its way or
     * waits for the retry of another, and to `sent` otherwise, also when there was none.
     */
    settle: async ms => {
      await Promise.race([settleSubmission().catch(() => {}), pause(ms)]);
      if (submitting || submissionWaits) return 'unresolved';
      return delivered === 'returned' && recoveryStale ? 'unkept' : delivered;
    },
    dispose,
  };
}
