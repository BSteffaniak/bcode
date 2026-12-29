# Bcode

**A terminal-native coding agent and Rust SDK built around explicit permissions, durable sessions, and first-class tools.**

Bcode keeps coding work close to the repository. Inspect code, run commands, review changes, manage worktrees, and return to persistent sessions from a keyboard-first terminal interface. Sensitive operations pass through visible permission policy instead of disappearing behind an opaque agent loop.

The same provider, tool, and session building blocks are available as a lean Rust library for applications that need an agent runtime without the TUI or daemon.

> [!IMPORTANT]
> Bcode is early alpha. APIs, configuration, and storage formats may change before the first stable release.

## Why Bcode

* **Made for the terminal.** Streamed output, rich Markdown, a command palette, session navigation, and native presentations for tools, diffs, files, and shell commands.
* **Control the work.** Plan and build agents expose different capabilities, while shell commands, file changes, worktrees, and other sensitive operations follow explicit `allow`, `ask`, or `deny` policy.
* **Keep the thread.** Sessions survive the terminal, can be reopened or forked, and can move into isolated Git worktrees when a task needs its own workspace.
* **Extend the agent, not just the prompt.** Providers, tools, authentication, commands, skills, and rich TUI surfaces can all be plugin-owned.

## Install Bcode

On macOS 13 or later and on Linux (glibc 2.35 or later), on ARM64 and x86-64:

```sh
curl -fsSL https://raw.githubusercontent.com/BSteffaniak/bcode/master/scripts/install.sh | sh
```

This needs no root. It checks the download against its published checksum, puts the command into `~/.local/bin`, and says when that directory is not in `PATH`. `bcode update` installs the next version and `bcode update --rollback` goes back; see [Install and update](docs/getting-started.md#install-and-update). For Windows, unpack the ZIP file of a [release](https://github.com/BSteffaniak/bcode/releases).

### Build from source

A source build needs the [stable Rust toolchain](https://www.rust-lang.org/tools/install) and [Node.js](https://nodejs.org/) 20.19+ or 22.12+ with npm, which the build helper uses to build the embedded X-ray web assets. It also compiles native code, which needs a C/C++ compiler and libclang (`build-essential` and `libclang-dev` on Debian and Ubuntu); on Windows, install Visual Studio Build Tools with C++ support and CMake as well:

```sh
git clone https://github.com/BSteffaniak/bcode.git
cd bcode
cargo xtask build --features static-bundled-plugins
```

Run `target/<host-target>/release/bcode` (or `bcode.exe` on Windows), replacing
`<host-target>` with the `host` value printed by `rustc -vV`, for example
`aarch64-apple-darwin`. The build uses this host target by default.

Use the build helper for executable builds: it assigns a fresh artifact identity so
new builds can coexist with already-running daemons. See
[Release builds](docs/release-builds.md) for raw-Cargo identity requirements.

The first interactive launch offers a quick connection choice: confirm a detected provider key, sign in, or add a key, then start working. Nonsecret choices are remembered in the resolved state root's `startup.toml`, separate from `bcode.toml`; healthy returning launches skip setup. Advanced setup remains available with `bcode --onboard`. The bundled provider integrations cover OpenAI-compatible APIs—including OpenAI API keys and ChatGPT subscription login—and Amazon Bedrock.

See [Getting started](docs/getting-started.md) for build choices and initial setup, or jump to the [CLI](#documentation) and configuration references.

## Use Bcode from Rust

Until the crate is published, depend on the repository directly. Pin a commit for applications that need reproducible builds.

```toml
[dependencies]
bcode = { git = "https://github.com/BSteffaniak/bcode", rev = "ff33ba113c7dd5e95ed7e65d0c59d0898b31168c", default-features = false }
```

Cargo does not apply this workspace's `[patch.crates-io]` entries to your build. Copy the ones it needs from the root `Cargo.toml` of the same commit into your own.

Bcode's lean SDK accepts application-owned model providers and does not require the TUI, daemon, bundled plugins, or network access:

```rust,no_run
use bcode::{ModelProviderInvoker, generate_text_builder};

async fn review(provider: &mut impl ModelProviderInvoker) -> bcode::Result<String> {
    let response = generate_text_builder()
        .model("your-model")
        .system("Review the patch. Be precise.")
        .prompt("Review the current changes")
        .run(provider)
        .await?;

    Ok(response.text)
}
```

Add text streaming, typed structured output, tools, middleware, retries, stateful sessions, persistence, memory, or embedded plugins as the application grows. Deterministic provider fixtures support SDK tests without credentials or network access.

Read the [SDK guide](docs/sdk.md) or explore the [executable examples](packages/bcode/examples).

## Extend Bcode

Bcode plugins are native Rust libraries with manifest-declared, versioned interfaces. A plugin can contribute model providers, tools, auth methods, commands, session importers, visual adapters, and complete terminal surfaces. Bundled plugins use the same boundaries and can be disabled independently.

Start with the [plugin guide](docs/plugins.md) and the [dynamic plugin example](examples/hello-plugin).

## Architecture

* **SDK:** the `bcode` facade runs providers, tools, and stateful agents in-process without a daemon or renderer.
* **Application:** the terminal client uses a local daemon for durable multi-client sessions and cross-process ownership.
* **Presentation:** neutral events and session views feed frontend-specific renderers.
* **Plugins:** domain services supply providers, tools, and UI contributions through explicit contracts.
* **Model router:** this workspace also contains [brouter](packages/router/README.md), a separately run OpenAI-compatible service for capability- and policy-based model selection. Normal Bcode use does not automatically enable that service.

## Documentation

### Start here

* [Getting started](docs/getting-started.md)
* [OpenCode Go: API-key setup and billing](docs/opencode-go.md)
* [OpenAI-compatible servers: settings and reasoning](docs/openai-compatible-provider.md)
* CLI and configuration references are generated from Bcode's command tree and Rust schema; [Getting started](docs/getting-started.md#configuration) shows how to build them locally.
* [TUI keybindings](docs/tui-keybindings.md)

### Work with Bcode

* [Permissions](docs/permissions.md)
* [Loading tools on demand](docs/tool-loading.md) (experimental)
* [Inbox: permissions, questions and workflow gates waiting on you](docs/inbox.md)
* [Worktrees](docs/worktrees.md)
* [BMUX integration](plugins/bmux-plugin/README.md)
* [Git client (`bcode git`)](docs/git-ui.md); build with `--features static-bundled-plugins,git-ui` to include it
* [Skills](docs/skills.md)
* [Session imports](docs/session-import-plugins.md)
* [Go on with a session](docs/sessions.md)
* [Managed external sessions](docs/managed-external-sessions.md)
* [Providers of machines](docs/machine-providers.md)
* [Credentials of machines](docs/machine-credentials.md)
* [Reasoning presentation](docs/reasoning-presentation.md)
* [Windows support](docs/windows-support.md)

### Build on Bcode

* [Rust SDK](docs/sdk.md)
* [Plugins](docs/plugins.md)
* [Composer file references](docs/composer-file-references.md)
* [Model provider contract](docs/model-provider-contract.md)
* [Frontend contracts](docs/frontend-contracts.md)

## Project status

Bcode is under active development at `0.0.1-alpha.1`. There are no published crates yet. Releases are built for ARM64 and x86-64 macOS, ARM64 and x86-64 Linux, and x86-64 Windows.

See [Contributing](CONTRIBUTING.md) for development and validation guidance and [Security](SECURITY.md) for private vulnerability reporting. Use [GitHub Issues](https://github.com/BSteffaniak/bcode/issues) for non-sensitive bugs and focused proposals.

## License

Bcode is available under the [Mozilla Public License 2.0](LICENSE).
