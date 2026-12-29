# Getting started

Bcode is currently an early alpha. There are no published crates yet.

## Install and update

On macOS 13 or later and on Linux (glibc 2.35 or later), on ARM64 and x86-64:

```sh
curl -fsSL https://raw.githubusercontent.com/BSteffaniak/bcode/master/scripts/install.sh | sh
```

The script needs no root. It downloads the release for your system, checks it against the checksum published beside it, runs it once, and only then puts it in place. It says where the files are and whether the command is in `PATH`. The checksum finds a damaged download; it comes from the same place as the release, so it does not prove who made it.

```sh
bcode update                  # install the newest version
bcode update --check          # only tell whether there is one
bcode update --rollback       # go back to the version before
bcode update --channel alpha  # follow the pre-releases as well, or `stable` to stop that
```

Running the install command again updates too, also for a version without `bcode update`. To pass options to the script, such as `--version v0.1.0`, end the command with `| sh -s -- --version v0.1.0`.

* The **stable** channel has the releases without a suffix such as `-alpha.1`; the **alpha** channel has all of them. Without a choice, Bcode follows stable, and takes the newest alpha only until there is a stable release. An update never installs an older version.
* All files of a version are in `~/.local/lib/bcode-releases/versions/<version>`, and one link selects the version, so an update that fails or is interrupted leaves the old version in use. The version before is kept, older ones are removed.
* Open windows and running daemons keep their version and their sessions. Bcode uses the new version when you start it again; each version has [its own daemon](daemon-lifecycle-architecture.md#identity-model).
* `BCODE_INSTALL_ROOT` and `BCODE_INSTALL_BIN` select other directories for the files and for the command. A `bcode` that is already there and not from the script is never replaced.
* `bcode update` refuses when Homebrew, Nix or something else installed the program. Update it there.

To uninstall, remove `~/.local/bin/bcode` and `~/.local/lib/bcode-releases`. Your configuration and sessions are in [other places](state-locations.md).

For Windows, unpack the ZIP file of a [release](https://github.com/BSteffaniak/bcode/releases) and keep its files together. The rest of this page builds Bcode from source; go on with [Choose a provider](#choose-a-provider) if you installed it.

## Prerequisites

To build from source, install:

* [Git](https://git-scm.com/)
* the [stable Rust toolchain](https://www.rust-lang.org/tools/install)
* [Node.js](https://nodejs.org/) 20.19+ or 22.12+ with npm, which the build helper uses to build the embedded X-ray web assets
* a C/C++ compiler and libclang for the native code Bcode compiles: `build-essential` and `libclang-dev` on Debian and Ubuntu, or Visual Studio Build Tools with C++ support and CMake on Windows

Bcode's full distribution build also compiles bundled OCR support, which needs CMake on every platform. The terminal-agent build below avoids that additional packaging.

## Build the terminal agent

Clone Bcode and build the TUI with its statically bundled providers, tools, commands, and integrations:

```sh
git clone https://github.com/BSteffaniak/bcode.git
cd bcode
cargo xtask build --features static-bundled-plugins
```

The helper includes the `app` feature and assigns a fresh artifact identity for each
build, allowing it to coexist with existing daemon artifacts. Do not substitute a
raw Cargo invocation without following the identity requirements in
[Release builds](release-builds.md).

Run `target/<host-target>/release/bcode`, replacing `<host-target>` with the
`host` value printed by `rustc -vV` (the build's default target). For example, on
Apple Silicon macOS:

```sh
./target/aarch64-apple-darwin/release/bcode
```

On Windows with the MSVC toolchain:

```powershell
.\target\x86_64-pc-windows-msvc\release\bcode.exe
```

The first interactive launch offers a quick connection choice. When a supported provider key is detected, Bcode shows its source, a recommended coding model, and billing guidance; one confirmation remembers the choice and opens the composer. You can instead sign in with a supported subscription, enter an API key, or open the advanced setup.

Bcode remembers nonsecret connection and model references in `<resolved state root>/startup.toml`, not in `bcode.toml`. Environment-backed connections require the selected variable to remain available on future launches; Bcode does not copy that key into the state file. Entered credentials and subscription tokens use the authentication backend. Explicit configuration, model profiles, and request overrides remain authoritative over remembered defaults. The remembered choice is state, not configuration, so it also works when configuration is read-only; see [Read-only configuration](#read-only-configuration). A session keeps the choice it started with: re-running onboarding changes new sessions, and daemon restart recovery replays the session's recorded choice without reading `startup.toml` again.

Healthy returning launches skip setup. Missing selected credentials, disabled providers, and locally known unsupported models produce targeted connection guidance rather than silently choosing another account. Detection and local catalog checks are not proof of remote authentication or credit. Providers without a bundled offline recommendation require explicit model selection in Advanced setup.

The setup remains available through `bcode --onboard` or `bcode onboard`. Each of its steps does its work in place, and all of them except the account and the model are optional:

| Step | What it does |
| --- | --- |
| Account | Signs in with a provider, or stores an API key in the authentication backend. |
| Model | Chooses from the models that this machine can use, and remembers the choice for later starts. With `[model.profiles]` in the configuration it offers those too. A profile that the configuration selects wins over another model until you change it there. |
| Permissions | Sets the permission mode of the conversation that the setup starts. Without a choice it is the mode of the launch, for example of `bcode --yolo`. |
| Theme | Saves the theme for every start. |
| Import sessions | Searches for sessions of other agents and imports the ones you select. |
| Start | Checks the account and the model, shows both with the provider, and opens the first conversation. |

A step that fails shows the reason and can be tried again or skipped. Closing the setup keeps what was saved. Opened from `/model` inside a conversation, the setup leaves out Permissions and Start, because that conversation goes on. Automation and noninteractive invocations do not open the setup.

Running `bcode` after setup opens the TUI. The client starts a matching local daemon automatically when needed; normal use does not require a separate server command.

## Read-only configuration

The setup saves accounts and a provider's model in the state directory, never in `bcode.toml`. `bcode login openai`, `bcode login xai` and `bcode provider configure bedrock` write the account and the model into `bcode.toml`. When that file is read-only, for example because Nix or Home Manager generates it, it stays as it is and Bcode uses its state directory:

* The account goes to the runtime account registry, `<resolved state root>/auth/subscriptions.json`. It holds no secrets; credentials stay in the vault or in the AWS credential chain.
* The model and account to start with go to `<resolved state root>/startup.toml`, the same choice that the first launch remembers. A new choice replaces the one before.

`bcode auth login PROVIDER` saves the account in the same registry. It also selects the account, but only when nothing else selects a model; otherwise it prints what does.

New sessions use the choice at once. The command prints both places and the `bcode.toml` lines that declare the same, to copy into the configuration that generates the file. Once they are there, the configuration decides and the saved choice is no longer used.

What the configuration declares always wins over the saved choice, and so do environment variables such as `BCODE_MODEL_PROVIDER` or a detected provider key. A startup preference from `/model-defaults` other than the remembered default also decides before it. The command then says that the choice is not in effect and what is used instead.

An account that the configuration declares keeps its settings too. `bcode provider configure bedrock --aws-profile NAME` therefore saves nothing when the declared account has another AWS profile, and prints the lines to change.

A configuration that selects a context uses only the accounts it declares. The commands save no choice in this case and show the lines to add.

`bcode auth status` and the setup screen (`bcode onboard`) tell where the selection in effect comes from. After signing out, the account stays selected; `bcode login` again with the same provider uses the same account and keeps its model unless `--model` names another. `bcode provider configure bedrock` keeps the AWS profile, region and endpoint that were saved for the same `--profile` when they are left out.

Without `--aws-profile`, a Bedrock account uses the default AWS credential chain of the Bcode daemon: its environment, the default AWS profile or the role of the machine. Bcode does not check beforehand that the chain finds credentials.

A Bedrock choice with a region, an endpoint or several models cannot be read by a Bcode older than this feature: it reports the file as unsupported and does not start a session with it. Delete `<resolved state root>/startup.toml` before going back to an older version. If `/model-defaults` recorded such a choice, delete `<resolved state root>/selection/preferences.json` as well. Other choices stay readable. If one of these files is damaged, `bcode auth status` names it.

A file that `BCODE_CONFIG` names counts as the user configuration: when it selects no model, the saved choice applies.

## Choose a provider

The bundled build includes two integrations for conversational model providers:

* **OpenAI-compatible:** OpenAI API keys, ChatGPT browser or device-code login, xAI, OpenRouter and OpenCode Go API keys, and configurable compatible endpoints. See [OpenAI-compatible provider](openai-compatible-provider.md) for the settings of compatible servers.
* **Amazon Bedrock:** models available through the Bedrock `ConverseStream` API and the active AWS credential chain, plus Anthropic and `OpenAI` models served through the Bedrock Mantle endpoint. See [Bedrock-hosted OpenAI models](bedrock-openai-models.md) for the GPT-5.6 tier and other `OpenAI` models.

For OpenAI or ChatGPT authentication, the canonical CLI flow is:

```sh
bcode auth providers
bcode auth login openai
bcode auth status openai
```

Use `--method api_key`, `--method chatgpt`, or `--method device` to choose a specific registered OpenAI authentication path. Provider secrets are enrolled through Bcode's auth flow rather than written directly into ordinary configuration.

Environment-based configuration is also supported, including `BCODE_OPENAI_API_KEY`, `OPENAI_API_KEY`, `BCODE_OPENAI_MODEL`, and the corresponding Bedrock and xAI variables. Run `bcode model list` to inspect models visible through the configured provider.

## Start working

Open Bcode in a repository:

```sh
cd path/to/repository
/path/to/bcode
```

Useful entry points:

* Run `bcode -n` to create a new session immediately.
* Run `bcode -n --worktree my-task` to start a session in a new Git worktree.
* Press `Ctrl-P` in the TUI to open the command palette.
* Use `/plan` for read-oriented analysis and `/build` when implementation is allowed.
* Run `bcode --continue` to go on with the last session of the project you are in.
* Run `bcode sessions`, or use `/sessions` or `/resume`, to choose from [all sessions](sessions.md).
* Use `/compact` to compact long context.
* Press `Esc` twice to interrupt active work.

Bcode asks before sensitive operations according to the active agent's policy. Permission dialogs show the normalized operation and support one-time, batch, and remembered decisions when applicable. See [Permissions](permissions.md) for configuration and precedence.

## Full distribution build

The complete release feature composition adds statically bundled Tesseract OCR, the interactive `bcode git` client, HTML pages (including page-engine rasterization of Mermaid diagrams), and the web renderer:

```sh
cargo xtask build --features distribution
```

This developer build embeds the browser TUI only when `BCODE_TUI_WEB_BUNDLE` names a built bundle.
Release automation and supported artifact targets are documented in [Release builds](release-builds.md).

## Configuration

Bcode loads global and repository-local `bcode.toml` files. Common locations include:

```text
~/.config/bcode/bcode.toml
<repository>/bcode.toml
<repository>/.bcode/bcode.toml
```

The documentation site generates its complete configuration and CLI references from the Rust schema and command tree. Until that site is publicly deployed, generate it locally with:

```sh
cargo run --release -p bcode_docs_site --bin bcode-docs-site -- gen --output dist
```

Focused guides:

* [TUI keybindings](tui-keybindings.md)
* [Permissions](permissions.md)
* [Worktrees](worktrees.md)
* [Skills](skills.md)
* [Session imports](session-import-plugins.md)
* [Plugins](plugins.md)
