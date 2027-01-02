# Browser-local BMUX session adapter

`bcode_tui_web` runs shared BMUX components in browser-local WASM Canvas.
HyperChad's production Actix integration hosts assets and typed application
requests. A web-enabled build with no embedded browser TUI, run without
`--tui-assets`, instead opens the separate HyperChad HTML application, which is
not this adapter. There is no browser
terminal emulator, PTY, shell, host filesystem port, or arbitrary service port.
Plugins retain ownership of domain presentation and behavior.

## Build and packaged launch

```sh
bash scripts/build-tui-web.sh NEW_OUTPUT_DIRECTORY
```

The output must not already exist, including as a dangling symlink. The script
enters the Nix flake toolchain, resolves the remote `bmux_web_renderer` through
locked Cargo metadata, copies that revision's `interactive-surface.js`, and uses
the lockfile's exact wasm-bindgen CLI version. When the Bcode toolchain lacks
WASM std, it enters the resolved BMUX flake. It does not change Cargo's target
directory or use a sibling checkout. Generation occurs in a private sibling
staging directory; publication refuses to replace an existing output.

Manifest schema 2 identifies the bytes of eight assets using SHA-256 and lengths,
and records the remote BMUX source, wasm-bindgen version and CLI executable hash.
Its compatibility tuple is `session_view: 1`, `browser_bridge: 1`, `canvas: 1`.
These hashes detect corruption/mixing; they are not publisher authentication.
The manifest is an asset inventory, not an asserted native-parity feature list.

For a checkout-built executable with the web-renderer feature
(`cargo xtask build --features static-bundled-plugins,web-renderer`; without
`static-bundled-plugins` it has no model providers or tools), use:

```sh
/path/to/bcode web --tui-assets /absolute/path/to/NEW_OUTPUT_DIRECTORY
```

It opens the list of sessions, or with `--session UUID` that session.

A web-enabled build embeds those same files in the executable when
`BCODE_TUI_WEB_BUNDLE` names the built directory; release builds require it. Its
normal `bcode web` launch uses the embedded copy and never reads files beside the
executable, checkout paths, or an acceptance-only route. `bcode web --verify-tui-assets`
validates the embedded distribution and prints its artifact digest. The command opens the private
launch URL through the platform browser opener; console output contains only a
redacted address, not a reusable capability URL. The browser receives a launch
token, not a daemon credential; it is valid for every session until that `bcode web` stops.
See [Sessions and addresses](#sessions-and-addresses) for where the page keeps it.

Static embedding serves these files from a page of your own. Its launch hash is
`#token=TOKEN&session=UUID&backend=ORIGIN`; without `session` it shows the list. Start `bcode web` with a fixed `--port` and
`--launch-token-file FILE`, which also writes the launch token to that file, readable only by you
and replaced once the server has its port. Whoever has the token can read every session, send
messages and approve tool calls until that `bcode web` stops, so they can run commands as you:
give it only to a page that you trust. The file stays when `bcode web` stops, but its token no
longer works. Use a separate file for each `bcode web` that runs at the same time, because each
launch replaces the file it is given. The page also supplies
trusted `globalThis.bcodeTuiConfig.allowedBackendOrigins` before bootstrap. The
backend independently needs explicit CORS policy (repeatable
`bcode web --allow-browser-origin ORIGIN`). A backend origin must use HTTPS
unless its host is `localhost`, `127.0.0.1` or `[::1]`. Never accept a URL-owned
allowlist. `src/browser-session.js` exports `mountBrowserSession` for hosts. A host document
should carry the Content Security Policy `frame-src 'none'`, as `browser/index.html` does: pages show in
`srcdoc` frames, which it allows, and it keeps them from navigating to an address.

## Sessions and addresses

* The list shows the title, directory, last activity and, where it applies, that a session runs or
  waits for an answer. It holds the sessions of every directory, newest activity first, and loads
  them in bounded pages. The newest page is read again every five seconds while the tab is visible.
* The search takes the words of a title or directory and `origin:APP`, like the session picker of
  the terminal. Up and Down move between the search and the sessions, Enter opens one, and Enter in
  the search opens the first.
* *New session* takes an existing directory. A relative path starts where `bcode web` was started,
  which is also what it suggests.
* *Sessions* below a session leads back to the list. Its access key is S (Alt+S in Chromium on
  Linux and Windows).
* The address names the session after `#session=`, so reload, back, forward, bookmarks and further
  tabs work. Leaving a session only stops showing it: its work goes on. A message that was just
  sent gets up to five seconds to arrive before the next view opens, which says
  when it was refused, failed or is still on its way. A draft and an unresolved submission stay in
  the memory of the tab until it is reloaded or closed.
* While other sessions keep the backend busy, opening one is tried five times, which can take about
  20 seconds.
* A session that cannot be opened says why: it was deleted, another Bcode daemon has it, or it needs
  repair or another build. This also replaces a session that is open when it happens. A damaged
  session whose catalog entry cannot be read is missing from the list, which says so.
* The launch token leaves the address at once. The tab keeps it in its session storage, for its
  reloads, and a new tab asks the open tabs of the same `bcode web` for it, in the browser and never
  over the network. The browser may write session storage into its profile, where the token is
  worthless once that `bcode web` stops. When no tab is left, run `bcode web` again. On a page of your own, with
  `backend` in its address, the token stays in the memory of the page: other pages may share that
  origin. Switching works there, but a reload needs the launch address again. The same holds for a
  page that is framed by one of another origin: it works with the launch token of its own address,
  and is neither given the token of an open tab nor gives its own.

## Capability and evidence matrix

Source presence is not acceptance. In particular, neither a source module nor
an old built artifact establishes that the latest source passes browser E2E.

| Area | Implementation boundary | Required evidence |
| --- | --- | --- |
| Composer and transcript | Shared BMUX editor and the V2 transcript engine (`bcode_tui_transcript`), fed by bounded history pages and live batches (TUI V2 spec section 3.7) | Real WASM editing, rendering, resize, selection/copy and committed hit geometry |
| Plugin visuals and interaction | Cards that the plugin frontends of `bcode web` render (`/api/session-view/card`); typed question ports; no browser-side domain replacement | Plugin fixture rendering, focus, validation and authoritative resolution |
| Images | Browser artifact/image adapter and retained compositor | Real image load, clipping, resize, stale identity rejection and disposal |
| Policy, history and actions | Typed browser policy (resolved theme, keymap, visual policy), the history-page and live routes, and the snapshot without transcript items | Applied theme/keymap revisions, engine paging and live resume, action identity enforcement |
| Submission durability | Browser session transport and application receipts | Exact retry identity, durable receipt, restart and stale response rejection |
| Distribution | Cargo-resolved bridge, exact bindgen ABI, manifest and packaged asset discovery | Fresh build, archived/extracted byte equality, tamper/mixed-protocol rejection, rollback and normal packaged launch |

Full artifact download is a bounded complete Raw-byte response, with a 64 MiB
limit, not a server-streaming interface. Do not confuse that download operation
with bounded artifact preview ranges or claim unbounded streaming support.

This table specifies acceptance obligations, not a claim that all scenarios have
passed. Full generalized parity must not be inferred from safe rejection of a
required feature. Cells, hits, focus, selection and images must use one committed
compositor geometry. Unknown revisions/identities fail closed rather than being
reinterpreted as supported older state.

## Input

* Keys, text, paste and compositions are applied in the order they were made, whatever arrived
  meanwhile. Only pointer and wheel events are dropped when another frame replaced the one they
  were mapped against.
* Requests run outside the queue that input goes through, so a slow answer does not hold it up. Two
  waits are deliberate: input after an answer to a dialog waits for the outcome, and a second
  message waits for the one being sent.
* Each event carries the input context of the frame the reader saw. Rust never lets it reach a
  dialog that was not shown then.
* A key is taken from the browser only when the effective keymap binds it to a command that this
  surface supports, or when it edits or navigates without a modifier. Paste, copy and reload
  otherwise work as in any page.
* A draft holds at most 64 KiB, and what cannot be inserted or sent is refused with a message. When
  only the preparation of a message shows that it cannot be sent, such as one that is too long, or
  when the agent refuses it, it returns to the composer. One that may have arrived is retained for an
  exact retry instead.
* A message that returns stands in front of what was typed meanwhile. Only then can a draft exceed
  64 KiB. Nothing more can be inserted until it is shorter, and until then it is not kept for a
  reconnect or a switch to another session, which a message says. What was kept last comes back
  then: the message as an unresolved submission, whose retry returns it again, and the next draft
  without later edits.
* A key that is held down never submits a message or answers a dialog, whatever the keymap binds.
  Nor does a key confirm a denial before that step was shown.
* The browser's copy and cut commands take what was selected in the last frame: in the editor that
  has the input, else in the transcript.
* Mermaid blocks show their source, as there is no diagram renderer here, and take no clicks.

## Validation and rollback

Run all build/test commands under the Nix toolchain:

* `nix develop --command cargo test --locked -p bcode_tui_web`
* `nix develop --command cargo clippy -p bcode_tui_web --all-targets -- -D warnings`
* `nix develop --command cargo check --locked -p bcode_tui_web --target wasm32-unknown-unknown --features wasm`
* `node --test packages/tui-web/tests/*.test.mjs`
* `python3 scripts/test-tui-web-e2e.py --self-test --bundle /absolute/real-bundle`
* `python3 scripts/test-tui-web-browser.py /absolute/real-bundle --chromium /absolute/chromium`
  runs the real WASM in Chromium without a backend. `tests/typing.html` types, pastes and copies
  with trusted key presses during slow refreshes and a stream.

The wasm check also compiles the tree-sitter C grammars. `nix develop` alone does
not configure the wasm C compiler and headers for them;
`scripts/build-tui-web.sh` does.

The production fixture requires explicit `BCODE_E2E_BUNDLE`,
`BCODE_E2E_CHROMIUM` and `BCODE_E2E_PYTHON`. No fake WASM is a substitute:

```sh
BCODE_E2E_BUNDLE=/absolute/extracted/bcode-browser-bundle \
BCODE_E2E_CHROMIUM=/absolute/chromium BCODE_E2E_PYTHON=/absolute/python3 \
  nix develop --command cargo test --locked -p bcode_hyperchad \
  --features renderer-html-actix --test browser_e2e \
  real_wasm_registered_router_durable_retry_and_restart -- --ignored --exact --nocapture
```

It first drives the real page in `tests/session-switching.html`: list, search, new session, prompt,
switching, back, reload, a second tab, frames of another origin and sessions that do not open.

That fixture exercises production Actix with an isolated fake provider; by itself
it does not prove the extracted CLI's normal packaged launch. Release verification
currently checks the embedded distribution (`web --verify-tui-assets`) and that a
deliberately mismatched `--tui-assets` directory fails before daemon startup,
rather than downgrading to another frontend.
Successful packaged launch needs separate browser evidence: invoke the extracted
executable's ordinary `web --session UUID` without `--tui-assets`, capture its
normal platform-opener URL privately, and verify the embedded assets, scoped
session and authenticated Canvas load. A test must not print that capability URL.
The fixture must seed its session through the same extracted executable's matching
daemon and explicit test configuration, not an integration-test daemon.

Packaged-launch coverage must use the same archived assets and isolated test state,
never the active daemon/session. CI archives the fresh bundle before acceptance,
extracts it, compares bytes, and supplies the extracted path to distribution and
browser tests. Release jobs consume the accepted archive rather than rebuilding
assets.

Rollback selects a complete previously accepted executable/assets archive with
matching protocols and daemon artifact identity. Do not replace individual JS,
WASM or manifest files in a running distribution. Preserve existing state and
keep different executable artifact identities isolated. The xtask real-bundle
test covers extracted byte equality, rejected extra entries/links, asset tamper,
exact restoration and mixed protocols; it requires `BCODE_E2E_BUNDLE` explicitly.
