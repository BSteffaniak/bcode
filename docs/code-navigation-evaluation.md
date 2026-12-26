# Code navigation by language servers: evaluation

This answers issue 20: are "go to definition", "find references" and "errors in this file" from a
language server worth a plugin? The prototype is `plugins/code-navigation-plugin`. It is an
experiment, is not bundled, and is not meant to be merged.

## Recommendation

**Do not build it now.** For this repository a server costs more than it gives:

* `rust-analyzer` needs 6 to 7 GB of memory for one worktree of Bcode, and gave no answer within
  6.7 GB to one of the 14 Rust questions. A session in a second worktree needs the same again.
* The first answer took 18 to 92 seconds. Text search took less than one.
* It is best where names are ambiguous, which is also where it is most expensive.
* In its safe mode it does not see generated code, and then says "no uses" where there are 18.
* `cargo check` finds more errors than the server, in 0.5 seconds for a small crate and 7 for the
  largest.

It did answer some questions much better than text search, so the idea is not wrong. Look at it
again when one of these holds:

* `rust-analyzer` answers these questions within about 2 GB (repeat the measurement below), or can
  share its state between worktrees.
* Bcode's users mostly work in small projects. There a server took 3 seconds and 550 MB.

## What was measured

* Base: commit `cb3b3124d`, 2,844 Rust files with 1.9 million lines. The machine had 4 processors
  and 8 GB of memory. rust-analyzer 1.101.0, deno 2.9.4 for TypeScript.
* No model took part. For each question a script ran the `rg` calls that a careful agent would make
  and, separately, one `rg` call to find the symbol and one navigation call. The `rg` patterns were
  written by somebody who knew the names, so text search is shown at its best. The lines that an
  agent reads afterwards to sort out wrong matches are not counted.
* Right answers for ten of the Rust questions come from the compiler: the item was marked
  `#[deprecated]`, and rustc reported every use. The other six were checked by hand.
* Every run was done once, so take times as rough sizes.

## 1. Which questions get better?

`R/W/M` is right, wrong and missed lines. Bytes are what the model reads. The first time includes
starting a server where the row says "cold".

| Question | Text: calls, bytes, R/W/M | Navigation: calls, bytes, R/W/M | First | Again |
| --- | --- | --- | --- | --- |
| Who calls `is_cancelled` of the SDK's `ServiceCancellation`? (16 types have one) | 2, 50,062, 169/353/1 | 2, 9,380, 151/0/19 | 51 s cold | 0.2 s |
| Who calls `set_session_permission_mode` through its trait? | 2, 3,734, 1/28/0 | 2, 345, 1/2/0 | 62 s cold | 0.2 s |
| Who calls `call_plugin_service` through its trait? | 2, 2,487, 1/19/0 | 2, 491, 1/4/0 | 2.2 s | 0.1 s |
| Where is `display` of `path-display` used? | 2, 10,589, 37/2/17 | 2, 3,910, 54/0/0 | 41 s cold | 0.2 s |
| What uses the field `summary` of `ToolPolicyPreparation`? | 2, 2,786, 6/13/0 | 2, 512, 6/0/0 | 92 s cold | 0.3 s |
| Who calls `RetainedRuntime::get`? | 2, 5,162, 31/5/26 | no answer | over 6.7 GB after 64 s | the same |
| Which `execute` is called here? | 3, 650, 1/1/0 | 1, 340, 1/0/0 | 18 s cold | 0.1 s |
| Which `waiter` is called here? (in a dependency) | 3, 470, 1/0/0 | 1, 428, 1/1/0 | 0.1 s | 0.1 s |
| Where is `ToolPolicyOperation::ReadOnly` used? | 1, 4,873, 44/2/0 | 2, 3,686, 44/0/0 | 30 s cold | 0.2 s |
| Who calls `page_surface` of its trait? | 1, 252, 3/0/0 | 2, 604, 3/3/0 | 0.1 s | 0.1 s |
| Who calls `invocation_context`? | 1, 1,379, 13/1/0 | 2, 1,388, 13/0/0 | 0.1 s | 0.1 s |
| Where is the trait `PluginTuiSurfaceFactory` used? | 1, 3,876, 31/3/0 | 2, 3,108, 31/0/0 | 0.1 s | 0.1 s |
| Who implements the generated trait `Tool`? | 1, 1,742, 18/0/0 | 1, 136, **0/0/18** | 0.1 s | 0.1 s |
| Where is the setting `bypass_step_out` read and documented? | 1, 1,868, 15/0/0 | 2, 328, 3/0/12 | 0.1 s | 0.1 s |
| TypeScript: who calls `stop` of `InspectorController`? | 1, 2,152, 2/5/0 | 2, 273, 1/1/1 | 1.7 s cold | 0.01 s |
| TypeScript: what uses the field `retained`? | 1, 2,108, 5/4/0 | 2, 771, 4/0/1 | 0.02 s | 0.01 s |

Text search missed nothing in 13 of 16 questions, navigation in 10 of 16.

* **Navigation is clearly better** for methods, fields and functions whose name many types share: the
  first five rows. Its answers are 3 to 11 times smaller and nearly free of wrong lines.
* **Text search is as good or better** for names that are rare, for settings and documents, and for
  generated code. That is 9 of the 16 questions.
* **It did not save calls.** The agent must still find the symbol first.
* **It misses things without saying so.** The 19 missed calls of `is_cancelled` are partly inside
  `tokio::select!`. `App.tsx` was missed because the packages of the web app were not installed. The
  "wrong" lines for trait methods are implementations, which the server lists with the calls.

### Errors in a file

Eight mistakes were appended to a small crate, one at a time:

| | rust-analyzer | `cargo check` |
| --- | --- | --- |
| Found | 3: syntax, wrong type, missing argument | all 8 |
| Missed | unknown name, unknown method, missing trait, use after move, unused variable | none |
| Time | 0.05 to 1 s | 0.5 s; 7 s after an edit in `bcode_server`, the largest crate |

On 14 files without any error it reported false ones in 3: `OUT_DIR not set` in the two crates with
generated code, and 10 KB about missing packages in `App.tsx`. Sending such reports to the model
after every edit would add noise and hide real errors, so automatic diagnostics are not worth it.

## 2. What does a server cost?

| | rust-analyzer, Bcode | rust-analyzer, small package | deno, web app |
| --- | --- | --- | --- |
| Project loaded | 5 s | under 3 s | under 0.1 s |
| First answer | 7 s (private function) to 92 s | 3 s | 1.7 s |
| Memory | 1.3 GB loaded, 3.7 GB after definitions, 6.1 to over 6.7 GB after references | 550 MB | 440 MB |

* **Why references cost so much:** the server has to work out the types in every file that contains
  the word. Private functions are cheap, a public `get` is not.
* **Settings help little.** Without test code (`cargo.allTargets = false`) the question about
  `RetainedRuntime::get` was answered in 73 seconds with 6.5 GB, but with 26 of 57 uses missing. The
  next question went over the limit.
* **Generated code costs a build.** With build scripts and macros on, and an own target directory as
  in a new worktree, the first question ran 161 seconds and wrote 2.5 GB to disk. The server then
  passed 6.7 GB, so the question about the generated trait stayed without an answer.
* **Worktrees and sessions.** Servers share no memory: three small projects took 549 MB each. Sessions
  in one worktree share a server at no extra cost.
* **Upkeep.** The user has to install the server, and its version has to match the toolchain.

## 3. Who starts and stops servers?

The prototype does this, and it worked:

* The plugin runs in the daemon and owns the servers: one per language and project. All sessions of
  the daemon use it. Two simultaneous questions started one server and got the same answer.
* The first permitted question starts a server. Nothing starts with a session.
* It stops when nobody used it for 10 minutes, when a third project needs one (least recently used
  first), when it needs more than 4 GB, and with the plugin. When its client was killed, it ended
  within 0.2 seconds.
* A daemon of another Bcode version starts its own servers. Sharing between them is not worth a design.

**After an edit** the prototype compares the times and sizes of all files before each question, and
sends the text of the changed ones first. The server handles messages in order, so there is no race
with its own file watcher. All 20 answers after edits of a file were right, in 48 to 75 ms. A new
file took 0.6 s and its removal 1.4 s. A restart was never needed.

## 4. Is it safe?

**Not with the servers' own settings.** A small project left a mark when its code ran:

| Mode | Build script | Macro | Compiler wrapper from `.cargo/config.toml` |
| --- | --- | --- | --- |
| rust-analyzer as it comes | ran | ran | ran |
| Build scripts, macros and checks off | – | – | **ran** |
| The same, and the environment sets `RUSTC` and the wrappers | – | – | – |

* The third mode is the default of the prototype. It costs the view of generated code.
* This is no sandbox. Cargo reads the project's configuration, and `rust-toolchain.toml` can choose the
  toolchain that rustup starts. These ways were not tested. An untrusted repository needs a real sandbox.
* A question that starts a server asks for permission like a change, and says which program starts
  where. A question to a running server only counts as reading. A call that was permitted as reading
  never starts one.
* Files outside of the workspace are refused as input. In answers they are named, but not quoted.
* The prototype offers the server no way to change files.

## 5. Which tools, which limits?

If it is built, two tools: `definition` and `references`. No diagnostics, no list of symbols.

* **Input:** path, line and the name on that line. Models count columns badly. When the name is not on
  the line, the answer says on which lines it is.
* **Limits:** 100 results, at most 500 on request, the rest counted by file; 160 characters per
  line; 6 lines of a definition; 30 seconds of waiting.
* **Not ready:** no error, but for example "No answer yet: rust-analyzer is still loading the project
  (Building), 12 s after its start. This says nothing about the code. Go on with text search, or ask
  the same again later." The server goes on working, so asking again is fast.
* **Nothing found:** the answer names what the server cannot see, because "no uses" was wrong above.

## A cheaper way for the hard questions

The method that gave the right answers here is useful by itself: mark the item `#[deprecated]`, run
`cargo check --workspace --all-targets`, read the warnings, and remove the mark. It sees macros and
generated code, needs no server, and gives a complete answer for the current platform. The first
check of the whole workspace took 7.5 minutes. A note about it in a skill would be enough.

## If it is built anyway

| Task | Finished when |
| --- | --- |
| 1. Tests with a fake server: slow, silent, crashing, lying | each case ends in a bounded, clear answer |
| 2. End servers with all their child processes, on Linux, macOS and Windows | no process is left after a crash of the daemon, on all three |
| 3. Memory limit outside of Linux | a server above the limit is stopped on all three |
| 4. Decide trust per project and store it | an untrusted project runs no code of its own, shown by a test for every way in section 4 |
| 5. `definition` and `references` as an optional plugin that is off by default | a session in a small project answers both through the daemon, and `bcode` works the same without the plugin |
| 6. Compare with a real model on small projects | fewer wrong changes or fewer tokens on at least 10 tasks; otherwise remove it |

## Questions for you

1. Stop here, as recommended?
2. If not: is a tool that is off by default and only for small projects worth tasks 1 to 6?
3. Should the note about `#[deprecated]` go into a skill?

## Not tested

* The tools in a running session. The measurements call the plugin's code directly; tests cover the
  permission facts and the declaration.
* A real model, macOS, Windows, and more than 8 GB of memory. How much `rust-analyzer` takes without
  a limit is therefore open.
* TypeScript with installed packages. They would probably repair the two missed lines.

## Repeat the measurement

Needs `rg`, `rust-analyzer` and `deno`. Line numbers hold for commit `cb3b3124d`: check it out, take
`plugins/code-navigation-plugin` from this branch, and add it to `members` in `Cargo.toml`. For
another commit, collect the answers again with `mark_uses.py` and correct those in `questions.json`.
From the repository root:

```sh
cargo build -p bcode_code_navigation_plugin --example measure
target/debug/examples/measure questions '{"wait_seconds":170,"max_memory_mib":6700}' path-display
target/debug/examples/measure edits '{"wait_seconds":120,"max_memory_mib":6700}'
target/debug/examples/measure healthy '{"wait_seconds":60,"max_memory_mib":6700}'
target/debug/examples/measure untrusted
target/debug/examples/measure sharing
```

Without IDs, `questions` asks all of them. With little memory, ask the cold questions of the table one
by one, because each adds to the server's memory. `edits` changes `packages/path-display/src` and puts
it back.

The questions, the right answers and the results are in `plugins/code-navigation-plugin/measure`.
`mark_uses.py` there places the `#[deprecated]` marks and collects the answers of the compiler.
