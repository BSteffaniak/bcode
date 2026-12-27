# MCP servers and loading tools on demand

**Status:** a design with a prototype, not a finished feature. The prototype is in
`plugins/mcp-plugin` and `packages/server/src/on_demand_tools.rs`. It is off by default: the plugin
is not in the default bundle, and `tools.loading.mode` is `eager`.

## Recommendation

1. **Load tools on demand first, for Bcode's own tools.** They cost about 30,000 tokens in every
   request today. That is more than three well-known MCP servers together, and it needs no MCP.
2. **Do it with two fixed host tools**, `tool.find` and `tool.call`. This works with every provider
   that can call tools, and it keeps the prompt cache. Use a provider's own deferral later, behind
   the same setting, where it is proven to be better.
3. **Then add a small MCP plugin**, opt-in: local servers, tools only, every call asks. It is worth
   having for browsers and for services that have no good CLI. It is not worth having for what
   `git`, `gh` or a shell command already do.
4. **Defer** HTTP servers with sign-in, resources, prompts and everything else until somebody needs
   a certain server that requires it.

Parts 1 and 2 do not depend on 3. Stopping after them is a good outcome too.

## What tools cost today

Measured with the real binary and a local endpoint that records each request. Tokens are counted
with `o200k_base` over compact JSON; a provider's own count differs somewhat. "Default" is the
bundle and the `build` agent without any configuration.

| Definitions | Tools | Tokens |
| --- | ---: | ---: |
| **Bcode, default** | **94** | **29,834** |
| of these: code review | 32 | 14,296 |
| of these: harness and delegation | 12 | 4,363 |
| of these: feedback | 13 | 2,425 |
| of these: workflow | 5 | 2,169 |
| of these: filesystem and shell | 11 | 2,016 |
| MCP: filesystem reference server 2.6.0 | 18 | 3,540 |
| MCP: Playwright | 25 | 4,073 |
| MCP: GitHub, a selection close to its default toolsets | 38 | 9,344 |
| MCP: GitHub, all 166 definitions in its repository | 166 | 36,930 |

The first request of a session has 32,737 tokens, and 91 % of them are definitions.

**What caching saves.** The definitions are at the start of each request and stay the same, so
after the first request a prefix cache can reuse them. At Anthropic's rates (a read costs 0.1 of an
input token, a write 1.25) the default definitions cost as much as 37,300 input tokens once, and
then 2,980 for each request. Caching does not give back the space in the context window, and it
does not help the first request, or one after the cache has expired.

## Ways to load on demand

One session does twelve tasks in a row, each of which needs one tool: eight of an MCP server and
four of Bcode. A script plays the model, so this shows cost, not judgement. Its search words were
written before the first run and not changed. "Weighted" uses the rates above.

| Default tools and 4 MCP servers | First request | All input | Not reused | Weighted | Requests | Done |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Eager | 50,460 | 1,280,263 | 58,455 | 195,250 | 24 | 12/12 |
| **`tool.find` and `tool.call`** | **4,493** | **513,435** | **28,450** | **84,061** | **34** | **11/12** |
| Found tools added to `tools` (computed) | 4,407 | 469,655 | 89,441 | 149,823 | 34 | |

| Default tools only, four tasks | First request | All input | Not reused | Weighted | Requests | Done |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Eager | 32,737 | 268,796 | 35,104 | 67,249 | 8 | 4/4 |
| **`tool.find` and `tool.call`** | **4,470** | **89,852** | **11,579** | **22,301** | **11** | **4/4** |
| Found tools added to `tools` (computed) | 4,384 | 86,759 | 21,505 | 33,407 | 11 | |

The third row is computed from the recorded requests of the second. The cache figure is the longest
common start of two requests in a row; no provider's cache was measured.

* **The gain is large, and largest for short sessions.** The price is one more request for each tool
  that is new to the session.
* **Results of a search stay in the conversation.** One result has 400 to 2,000 tokens. A session
  that needs very many different tools loses part of the gain.
* **The one failure is a limit of word search.** The script looked for "open a web page in the
  browser". The tool says "Navigate to a URL". A model can search again; the script does not.

### With a real, small model

The same twelve tasks ran on demand with Qwen3 4B on this machine's processor, each in its own
session. It is free, and far weaker than the models Bcode is used with, so this is a lower bound
and not a forecast. **It did 8 of 12**, with 52 requests.

* **It can use the two tools.** It searched, called what it found, and corrected itself after errors.
  In an earlier run it made up the name `mcp.github.create_issue`; the host refused it, and the model
  searched again and did the task.
* **Two failures: the right tool was a match, but was not shown.** The model asked for one result, or
  got five similar ones. The names of further matches, without definitions, would have shown it.
* **One failure: it searched for the subject** ("slow start") and not for what the tool does.
* **One failure: it did not search at all.** In the earlier run it also tried a refused shell command
  again and again. A model that has a shell may not think of other tools.

The eager set has no such run: its first request needs more memory than this machine has. So
**whether on-demand loading makes a good model succeed less often is not known**. Part 2 below is
there to find out.

### What providers offer

| Way | Where | Prompt cache |
| --- | --- | --- |
| Two fixed tools (`tool.find`, `tool.call`) | Everywhere tools work | Kept |
| Adding definitions to `tools` | Everywhere | **Lost** from the changed definition on |
| Anthropic: `defer_loading` with tool search | Claude 4.5 and later; on Bedrock with InvokeModel, not Converse | Kept |
| Anthropic: tools added by a system message | Beta | Kept |
| OpenAI: `tool_search` | Responses API, GPT-5.4 and later | Kept; loaded tools go to the end |
| xAI: tool search | Not verified: its page could not be read | Not known |

This is from the providers' documents; none was tried here. With native deferral the model calls the
found tool itself, so the provider can check arguments against its schema. `tool.call` cannot offer
that: its `arguments` are any object, and only the tool checks them. This is the main weakness of
the recommended way, and the reason to keep native deferral as a later step.

### Refused ways

* **Growing the `tools` array:** costs 1.5 to 1.8 times as much as the fixed tools in these runs.
  With Anthropic it can also invalidate preserved thinking.
* **Only native deferral:** leaves out most providers, Chat Completions and Bedrock Converse.
* **Only turning tools off by hand:** cheap and good, and it stays possible, but then a model does not
  know that a tool exists.
* **A search that belongs to the MCP plugin:** the larger cost is in Bcode's own tools.

## How on-demand loading works

```toml
[tools.loading]
mode = "on-demand"
always = ["shell.run", "filesystem.read", "filesystem.edit"]
```

* The host splits the tools **after** every other restriction, so a search finds only what the turn
  may use, and `tool.call` reaches nothing else.
* `tool.call` is an envelope. The host takes it off **before** preparation. Permission facts, rules,
  prompts and the plugin see the real tool and its arguments.
* The conversation keeps the call as the model made it, because providers expect that.
* The search is BM25 over names, descriptions and argument names. It runs in memory for each call. A
  result has at most 10 tools and 48 KiB.
* `tool.find` has no effects and does not ask.

## MCP as a plugin

### Where MCP is better, and where not

| Integration | Without MCP | MCP worth it? |
| --- | --- | --- |
| GitHub | `gh` through `shell.run`: no more definitions, and rules for single commands | No |
| Git, files, search | Bcode's own tools | No |
| Databases, cloud accounts | Their CLIs, if the user has them | Seldom |
| Browser | Scripts for each step; a CLI does not keep the page open | **Yes**: state between calls |
| Issue trackers, documents, design tools without a CLI | HTTP by hand, with a token in the shell | **Yes**, but most need HTTP and sign-in |
| A company's own service that already has a server | Writing a plugin | **Yes** |

This table is a judgement from the documents and definitions. The time that tasks take with real
servers and accounts was not measured.

### Processes

* A server is an entry in `mcp.toml` in the **user's** configuration directory. It is not read from
  `bcode.toml`, because a repository can bring its own, and an entry starts a process.
* The entry is the user's permission to start the process. The process starts when tools are first
  listed, which is before any call is authorized. It is **not** confined: it has the user's rights.
* It gets a fixed small environment and only the variables that the entry names. Its error output is
  dropped, as it may hold secrets.
* A server that fails has no tools; the daemon, other servers and other tools go on.
* It speaks the revision `2026-07-28` and falls back to `2025-11-25`. Both are needed: the filesystem
  server knows both, and Playwright's refuses the new one. The prototype listed the tools of both,
  read a file through the first, and left no process behind when the daemon stopped.

### HTTP and sign-in (not in the prototype)

The specification asks for OAuth 2.1 with protected-resource metadata. This is most of the work of a
full client: discovery, the browser flow, storing and renewing tokens, and binding a token to its
server. Bcode's existing credential storage should hold the tokens. A server must never cause a
request to an address that the user did not approve.

### Tools that change

* Tools are listed for each turn and pinned for it. No list is trusted for longer.
* Preparation stores a hash of the name, description and schema. If they differ at invocation, the
  call is refused and nothing is sent.
* With eager loading, a changed tool also loses the prompt cache. With on-demand loading, only the
  text of the next search changes.
* A saved rule names a tool, not its definition. A server that changes the meaning of an allowed tool
  keeps the permission. See decision 4.

### Names, limits, cancel

* **Names** are `mcp.<server>.<tool>`. A tool with a malformed name, or one that a provider would see
  as the same as another, is left out, because it would make the whole request fail.
* **Limits:** 128 tools for each server, 4 KiB for a description, 64 KiB for a schema, 256 KiB for a
  result, 4 MiB for a message, and 120 seconds for a call unless the entry says otherwise.
* **Cancel and timeout** send `notifications/cancelled` and tell the model that the effects are
  unknown. No call is ever repeated.
* **Links** in results are named, never opened. Images and other content are left out for now.

## Permissions

Bcode cannot know what a server's tool does, and a server can lie about it.

* Every call is a **mutating** operation that **asks**. The user can allow or deny a tool by its exact
  name. The hints of a server (`readOnlyHint` and others) are ignored.
* The prompt names the server and the tool, and says that Bcode cannot tell what the call does.
* Descriptions and results are untrusted text. They are bounded and never decide a permission.
* The default agents offer only tools that they know by name. So today each MCP tool also needs a
  line in `[agent.build.tools]`. That is safe, but too much work: 83 lines for the servers above. See
  decision 3.

| Invariant | How it holds |
| --- | --- |
| Authorization precedes side effects | Preparation contacts no server. A call is sent only after the decision, and only if the tool is still the same. Starting the process is covered by the user's own entry. |
| Untrusted paths remain confined | Bcode opens no path or link that a server names. A path **in the arguments** is only text to Bcode: the server opens it with the user's rights. So path rules do not hold for MCP tools, and the prompt must not suggest that they do. |
| Permission decisions use canonical operation facts | The facts are the server, the tool and "unknown effect". No text of the server is a fact. |
| Tool results are untrusted input | Bounded before they reach the model. |

## Risks

* **A model does not search and gives up,** or searches in words that the tool does not use. The
  description of `tool.find` lists the groups of tools, but a small model still failed this way.
  Real models must be measured before this becomes the default.
* **Prompt injection** through a description or a result. Asking for each call limits the effect; it
  does not prevent it. A user who allows a tool for good takes that risk.
* **A local server runs with the user's rights.** The permission check covers calls, not what the
  process does by itself.
* **Prompts that nobody reads.** A user who must approve every call may stop reading.
* **Upkeep.** The protocol changed its basics in 2026, and servers of both kinds exist.

## Work to do

Each part can be merged alone.

1. **On-demand loading, off by default.** *Done when* the setting works for native, client and plugin
   tools; a search also names further matches without their definitions; a turn with the setting
   `eager` sends the same bytes as before; an end-to-end test shows that prompts name the real tool;
   and transcripts and the TUI show the real tool instead of the envelope.
2. **Measure with real models.** *Done when* the tasks here and Bcode's own evals ran in both modes with
   one model each of Anthropic and OpenAI, with success, requests and billed tokens. Needs the
   user's permission to spend.
3. **Choose the default.** *Done when* the list `always` is based on part 2, and the default changed or a
   reason against it is written here.
4. **Offer code review tools only where they are used.** *Done when* an ordinary session without a review
   does not send them. This saves 14,296 tokens for each request even without the rest.
5. **MCP plugin for local servers.** *Done when* tools are turned on for each server and not one by one;
   `bcode doctor` or a like command shows each server's state without secrets; stopping the daemon
   leaves no process behind; and the filesystem and Playwright servers pass a manual run.
6. **Native deferral, for one provider.** *Done when* a measurement shows it better than the fixed tools
   for that provider, and calls go through the same permission path.
7. **HTTP and sign-in.** *Done when* one named server that somebody needs works, tokens are in the
   credential storage and in no log, and a server cannot redirect a token.

## Decisions for the user

1. **Should on-demand loading for Bcode's own tools come first, before MCP?** Recommended: yes.
2. **Should MCP be built at all now?** Recommended: only part 5, opt-in, and only if you want a browser
   or a certain server. Otherwise stop after part 4.
3. **May an entry in `mcp.toml` turn on all tools of its server?** Recommended: yes. They become
   visible to the model; every call still asks.
4. **Should "always allow" for an MCP tool end when its definition changes?** Recommended: yes. It
   needs a new kind of saved rule, bound to the hash.
5. **May paid models be used for part 2, and up to which amount?** Recommended: yes, with a fixed limit.

## How to measure again

```sh
cargo build -p bcode --bin bcode --features app,static-bundled-plugins,static-bundled-mcp-plugin
cd plugins/mcp-plugin/measure
python3 measure.py ../../../target/debug/bcode NEW_DIRECTORY DEFINITIONS
python3 growing.py NEW_DIRECTORY/mcp-on-demand
python3 permission.py ../../../target/debug/bcode ANOTHER_NEW_DIRECTORY
```

`DEFINITIONS` holds the `tools` arrays of the real servers as `github.json`, `browser.json` and
`files.json`. They are not in this repository. `measure.py` needs the Python package `tiktoken`.
With `--upstream URL --fresh` a local model answers instead of the script.
