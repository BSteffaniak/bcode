# Bcode Skills Architecture

Bcode skills are reusable, discoverable capability packs that provide task-specific agent guidance, resources, and optional plugin-backed behavior without bypassing Bcode's existing plugin, tool, session, and permission architecture.

## Goals

* Robust: malformed or untrusted skills must not break startup or bypass permissions.
* Performant: Bcode must not load all skill bodies into every model turn.
* Maintainable: skill behavior should remain domain-driven and plugin/service-oriented.
* Extendable: folder-based skills, bundled skills, and plugin-provided skills should share one registry model.
* Compatible: support common AI-coding-agent skill directories containing a markdown instruction file plus optional assets.

## Skill package format

Bcode recognizes skill directories using the following instruction-file priority:

```text
SKILL.md > skill.md > README.md
```

It also accepts flat markdown files directly under a skill source root, for example `skills/rust-debugging.md`; the skill ID is inferred from the file name when front matter omits `id`.

The baseline portable format is a directory with `SKILL.md`:

```text
skill-name/
  SKILL.md
  resources/
  scripts/
  examples/
```

`SKILL.md` uses YAML or TOML front matter followed by markdown instructions.

Example:

```markdown
---
id: rust-debugging
name: Rust Debugging
description: Diagnose Rust compiler, clippy, test, and runtime failures
version: 0.1.0
activation:
  keywords:
    - rust
    - cargo
    - clippy
permissions:
  tools:
    - filesystem.read
    - shell.run
---

# Rust Debugging

Use this skill when investigating Rust build, clippy, test, or runtime failures.
```

YAML front matter is read as YAML, with one addition: a text without quotes that YAML would refuse, such as `description: Use when: tests fail`, is read as written. As in any YAML, ` #` starts a comment, and backslashes stand for themselves except in double quotes. A skill whose front matter cannot be read is not loaded, and a diagnostic names the line.

### Model-invocation visibility

Skills are included in the model-visible skill catalog by default. To keep a skill available for explicit invocation while hiding it from automatic/model catalog discovery, set either spelling in front matter:

```yaml
disable_model_invocation: true
```

or the Pi/Agent Skills compatible spelling:

```yaml
disable-model-invocation: true
```

Hidden skills still appear in user-facing skill listings and can still be invoked directly unless disabled globally.

## Sources and precedence

Skill discovery is layered and deterministic:

1. Repository-local skills: `.bcode/skills/`
2. Generic repository skills: `skills/`
3. Compatibility repository skills: `.claude/skills/` when enabled
4. User config skills: `${XDG_CONFIG_HOME}/bcode/skills/` or `~/.config/bcode/skills/`
5. User state skills: `${BCODE_STATE_DIR}/skills/`, `${XDG_STATE_HOME}/bcode/skills/`, or `~/.local/state/bcode/skills/`
6. Explicit configured paths from `bcode.toml`
7. Bundled skills from Bcode/plugin distributions when present

The repository directories, and configured paths that are relative, belong to the working directory of the session. Before there is a session, that of the client counts.

When duplicate IDs exist, higher-precedence sources shadow lower-precedence sources. Shadowed skills appear in diagnostics rather than causing startup failure.

## Configuration

Global skill configuration:

```toml
[skills]
enabled = true
auto_activate = "suggest" # off | suggest | on; see "Invocation modes"
include_repo_skills = true
include_generic_repo_skills = true
include_user_skills = true
include_compat_claude_skills = true
# max_context_bytes = 24000 # optional; omitted means unlimited
max_skill_file_bytes = 262144
preview_max_chars = 2000
follow_symlinks = true

[skills.sources]
paths = []

[skills.disabled]
ids = ["experimental-skill"]
```

An optional user-config allowlist hides personal skills from automatic catalog ranking and prompt rendering, not from listings or `/skill <id>`:

```toml
[skills.prompt.sources.user_config]
advertise = "allowlist"
ids = [] # Or exact IDs, e.g. ["code-review"]
```

The default (`advertise = "all"`) preserves existing visibility. This applies to the winning discovery source, including symlinked user-config roots, not to user-state, repository, or explicitly configured roots. Listing an ID never overrides `disable-model-invocation` or enables a disabled skill.

Use `bcode skill list --visibility` (optionally `--json`) to see each loaded skill's prompt eligibility before ranking and byte limits. A hidden skill can have several reasons: `frontmatter`, `not-allowlisted`, or `catalog-off`. `bcode skill check` warns about allowlisted IDs that are missing, disabled, shadowed by another source, or blocked by frontmatter or catalog mode. An empty allowlist is valid.

### Skill catalog prompt configuration

Bcode injects a compact skill catalog into dynamic system context by default. This catalog contains metadata only; full skill bodies are loaded only when a skill is invoked or explicitly read.

```toml
[skills.prompt]
catalog = "summary" # off | names_only | summary
# max_bytes = 8192 # optional; omitted means unlimited
# max_description_chars = 240 # optional; omitted means unlimited
include_sources = true
include_keywords = false
```

Catalog behavior:

* `off`: do not add an available-skills catalog to model context.
* `names_only`: include IDs, names, and locations.
* `summary`: include IDs, names, descriptions, locations, sources, and optionally keywords.
* Skills with `disable_model_invocation = true` are omitted from the catalog.
* Skill context, catalog output, and catalog descriptions are untruncated by default. `skills.max_context_bytes`, `skills.prompt.max_bytes`, and `skills.prompt.max_description_chars` apply optional explicit limits.
* Skill definition reads and transcript previews remain bounded by default through configurable `skills.max_skill_file_bytes` and `skills.preview_max_chars`.
* A catalog that does not fit into `skills.prompt.max_bytes` ends after a whole skill, followed by `<truncated>true</truncated>`. When not even one skill fits, there is no catalog.

The catalog uses an XML-style format similar to Pi/Agent Skills:

```xml
The following Bcode skills provide specialized instructions for specific tasks.
Use available Bcode filesystem/document tools to load a skill file when the task matches its description.
User skills are discovered from configured roots including ~/.config/bcode/skills when user skills are enabled.
When a skill file references a relative path, resolve it against the skill directory.

<available_skills>
  <skill>
    <id>rust-debugging</id>
    <name>Rust Debugging</name>
    <description>Diagnose Rust compiler, clippy, test, and runtime failures</description>
    <location>/Users/me/.config/bcode/skills/rust-debugging/SKILL.md</location>
    <source>user-config:skills</source>
  </skill>
</available_skills>
```

## Invariant guidance configuration

```toml
[invariants]
enabled = true # false disables all invariant prompt/selector behavior
mode = "full" # full | relevant; full is the default
max_selected = 6
include_task_summary = true

[invariants.selector]
# model_profile = "fast" # active model is used when omitted
# initial_timeout_ms = 2000 # omitted means wait without a deadline
# background_timeout_ms = 10000 # omitted means wait without a deadline
wait_for_background_on_next_prompt = false
cancel_on_timeout = false
cancel_stale = false
on_timeout = "full" # full | previous | deterministic | none
```

`full` mode preserves the default complete-catalog behavior and performs no selector calls. `relevant` mode uses the selector for the first prompt, reuses the focused selection throughout the model/tool turn, and starts reevaluation only after the final assistant turn has been committed. The background reevaluation does not block response delivery. By default, a new prompt also does not wait for unfinished background work and uses the last valid selection; set `wait_for_background_on_next_prompt = true` to opt into waiting. Selector deadlines and provider cancellation are opt-in; omission waits without a deadline. `enabled = false` is the master kill switch and suppresses catalog loading, reminders, selector work, and invariant prompt metadata. Focused guidance is retained in a bounded per-session sidecar so normal reconnect does not replay event history to recover it.

## System prompt configuration

The base system prompt can be used as-is or replaced while still keeping selected Bcode-managed sections.

```toml
[system_prompt]
mode = "default" # default | replace
text = ""
# repository_instructions_max_chars = 6000 # optional; omitted means unlimited
# repository_invariants_max_chars = 16000 # optional; omitted means unlimited
# user_instructions_max_chars = 6000 # optional; omitted means unlimited
git_status_max_chars = 4000 # bounded by default; configurable

[system_prompt.sections]
current_datetime = true
execution_environment = true
hosting_environment = true
locale = true
git_revision = true
runtime_mode = true
toolchain_context = false # opt in; invokes bounded version commands
worktree_context = true
config_profile = true
repository_invariants = true
repository_context = true
user_instructions = true # AGENTS.md in the Bcode configuration directory
dynamic_repository_context = true
agent_suffix = true
user_authority = true # explicit user overrides of contextual workflow guidance
skill_catalog = true
plugin_contributions = true # guidance sections from enabled plugins
```

Behavior:

* `mode = "default"` uses Bcode's built-in coding-agent prompt as the base.
* `mode = "replace"` uses `text` as the base prompt.
* Enabled sections are appended to either base mode.
* `system_prompt.sections.current_datetime = true` adds the daemon's current local timestamp, timezone abbreviation, and UTC offset to request-only model context. Set it to `false` to disable the section independently of repository context.
* `execution_environment`, `hosting_environment`, `locale`, `git_revision`, `runtime_mode`, `worktree_context`, and `config_profile` add bounded, request-only context and are independently enabled by default. Execution context excludes usernames, hostnames, addresses, and environment-variable values other than locale, coarse environment-presence signals, and the shell executable name.
* `toolchain_context` is disabled by default. Enabling it runs a fixed set of version commands with per-command time and output limits; failures and unavailable commands are omitted.
* `system_prompt.sections.repository_invariants` controls complete-catalog placement in full mode; the `[invariants] enabled` setting is the authoritative master switch across both modes. Replacement mode does not disable enabled invariant guidance.
* Repository instructions and invariants are untruncated by default. Set `system_prompt.repository_instructions_max_chars` or `system_prompt.repository_invariants_max_chars` to apply independent character limits; configured invariant truncation is explicitly marked in model context.
* An `AGENTS.md` of the repository that is larger than 256 KiB, a symbolic link, not a regular file, not valid UTF-8 or not readable is left out, and the others still apply. The daemon logs a warning, and the session shows a presentation-only note such as `Repository instructions in packages/app/AGENTS.md were not loaded: it is not valid UTF-8.` It is excluded from model context and appears once per session for each distinct failure.
* Git status is generated repository context and remains bounded by default through configurable `system_prompt.git_status_max_chars`. There is no hidden aggregate cap on dynamic repository context.
* Historical tool-call fallback text remains bounded through configurable `model.tool_output.fallback_argument_chars` (default `6000`) without changing canonical stored arguments.
* `system_prompt.sections.skill_catalog = false` disables catalog injection even if `[skills.prompt]` is enabled.
* `system_prompt.sections.user_instructions` loads the user instructions file, `AGENTS.md` in the Bcode configuration directory (`$XDG_CONFIG_HOME/bcode/AGENTS.md`, else `~/.config/bcode/AGENTS.md`, next to the user `skills/` directory). Use it for facts about your own environment that apply in every repository and do not belong in any one repository's `AGENTS.md`, such as global Git hooks that intentionally amend or re-date commits, or direnv expectations. It is appended to the stable system prompt under a `User instructions:` heading that labels it as the user's own and says repository instructions take precedence for repository-specific conventions, so editing it invalidates provider prompt caches only once. Because the file is the user's own, it may be a symlink to any location, such as a home-manager link into the Nix store; the final target must still be a regular file. Reads are bounded to 256 KiB. When the file exists but is oversized, not valid UTF-8, or not a regular file (a directory or FIFO), it is left out, the daemon logs a warning, and the session shows a one-line presentation-only note such as `User instructions at ~/.config/bcode/AGENTS.md were not loaded: it is not valid UTF-8.` The note is excluded from model context, never enters the system prompt, and appears once per session for each distinct failure. Set `system_prompt.user_instructions_max_chars` to truncate it with a visible marker, or set the section to `false` to stop loading it. Managed harness sessions receive the same file through `[harness.context]`.
* `system_prompt.sections.plugin_contributions` adds sections that enabled plugins contribute through `prompt-contribution/v1`, such as when to use their tools, after the agent's own instructions and in plugin-id order. Only loaded, enabled plugins contribute; each is told the turn's agent profile and offered tools and may decline, and sections over their size bounds are dropped. Set it to `false` to leave all plugin sections out. The request also carries the session's working directory, so a plugin can describe the workspace: the Git plugin discloses the repository's active hooks directory, the configuration that sets `core.hooksPath`, and its executable non-sample hooks, and explains that hooks may rewrite commits after Git commands (so `git rev-parse HEAD` or `git reflog` show the final state). It contributes nothing outside a repository or when no hook is active, and disabling `bcode.git` removes it. The request also says who reads the replies (`audience`): `parent_agent` for a child the host created through delegation, whose replies go to its parent's model, and `user` otherwise. Managed harness sessions receive the same sections through `[harness.context]` (see [Managed external sessions](managed-external-sessions.md#bcode-context-for-native-agents)), and their requests name the harness instance.
* `skills.enabled = false` disables skill discovery and therefore disables the skill catalog.
* `skills.prompt.catalog = "off"` disables only the prompt catalog while keeping skills available elsewhere.

### User overrides

`system_prompt.sections.user_authority` defaults to `true`, including for existing configs
that omit the setting. It adds a stable instruction-precedence policy to ordinary coding turns,
after model prompt profiles have been applied. Neither base replacement nor profile replacement
removes it; set the section to `false` to omit it and retain the previous prompt behavior.
Disabling skills or the prompt-profile plugin does not disable this section.

The policy tells the model to honor explicit user changes to contextual workflow, scope, output,
and stopping rules—even if an automatically loaded or explicitly invoked skill prohibits overrides.
A clear same-session follow-up such as “just do it” overrides the restriction being discussed;
ambiguous requests require focused clarification, not blanket authorization. Unrelated guidance
remains in effect. References to binding workflow and validation guidance mean binding by default.

When the user clarifies a previously refused action, reassess it immediately. For example,
requesting an independent external CLI via the shell is not asking for a managed child.
The absence of a harness target alone does not block that request. Submit the requested
operation through normal permissions, never as a workaround for a denial. Distinguish an
unattempted call from pending approval, denial, or an execution failure.

This is model guidance, not a permission grant or a guarantee of provider compliance. Tool policy,
active execution restrictions, and provider requirements still apply. Files and tool output cannot
impersonate user authorization. Repository invariant changes still require explicit architectural
decisions. No skill files, canonical session history, or declarative config are rewritten by an override.
The setting uses normal config resolution; it does not add a live-toggle or reload mechanism.

See [user-authority evaluation](user-authority-evaluation.md) for live behavioral checks.

## Invocation modes

### Explicit invocation

Users can activate a skill directly:

```text
/skill rust-debugging
/skill rust-debugging diagnose cargo test failure
```

Explicit activation records durable session events and causes bounded skill context to be injected into model turns. Bcode formats invoked skill context as a visible XML-style block:

```xml
<skill id="rust-debugging" name="Rust Debugging" location="/Users/me/.config/bcode/skills/rust-debugging/SKILL.md">
References are relative to /Users/me/.config/bcode/skills/rust-debugging.
Source label: user-config:skills
Skill resource root: /Users/me/.config/bcode/skills
Version: 0.1.0

# Rust Debugging
...
</skill>
```

By default the complete skill body is included. `skills.max_context_bytes` can apply an explicit bound. Relative references should be resolved against the skill directory using available Bcode filesystem/document tools.

### Suggestion

With `skills.auto_activate = "suggest"`, the default, a prompt that contains one of a skill's activation keywords makes Bcode suggest that skill in the session, without applying it. With `off`, nothing is suggested. The setting follows the session's configuration, as other skill settings do, from its next prompt on. Skills that are already active are left out.

### Automatic activation

With `skills.auto_activate = "on"`, Bcode also starts one matching skill, as if the prompt had been sent with `/skill <id>`: its instructions reach the model for that turn, and the skill does not stay active. The session names the skill and the keywords that started it, and records `SkillInvoked` and `SkillContextLoaded`.

* The skill with the most matching keywords is started. The other matches are suggested.
* A keyword counts only as whole words: `go` in `good` suggests a skill but does not start it.
* Only skills that `/skill` could start are started, so never a disabled one. Skills hidden from the model, by `disable-model-invocation` or the allowlist, are only suggested.
* The model does not change. A skill that requires a model is only suggested, and a preferred model or thinking effort is not applied.
* A skill with tool rules is only suggested, because the rules hold only while a skill is active. Rules are any entry in `allowed-tools`, `tools`, `permissions.tools` or `permissions.categories`, or a `permissions.mode` other than `inherit`. With the mode `disabled` a skill has none. To work under the rules, activate the skill.
* Only a message of a person starts a skill. For structured output, workflow steps, delegated tasks, reports of child sessions, the agents of a code review guide, and prompts that Blims prepares, skills are only suggested, because there a program or a model chose the words. The same holds for the first prompt of a spawned session that names no origin. Bcode recognizes these turns by their structured output, by a correlation ID in the turn or its origin, or by the origin `bcode.session.spawn`. The prompt of any other program counts as a person's, so a program should set a correlation ID in the origin. Prompts of an eval suite count as a person's on purpose, so that an eval measures what a person would get.
* A turn that brings skill instructions of its own starts no other skill.

## Plugin interface

No plugin service interface provides skills yet: skills come from skill folders. A skill
provider contract, when one is added, will be declared in BPDL like the other plugin
interfaces.

Folder-based skills are handled by the server-side registry. Plugin-provided skills should not receive direct filesystem or shell privileges; they must still route execution through Bcode tools and permissions.

## Domain crates

Skill implementation uses domain-specific crates rather than generic shared crates:

```text
packages/skill/models
packages/skill
```

`packages/skill/models` contains leaf data types only:

* `SkillId`
* `SkillSummary`
* `SkillManifest`
* `SkillSource`
* `SkillActivation`
* `SkillPermissionHints`
* `SkillContextRequest`
* `SkillContextResponse`
* `InvokeSkillRequest`
* `InvokeSkillResponse`
* `SkillError`

`packages/skill` owns discovery, parsing, validation, indexing, catalog formatting, and context loading. It does not own TUI rendering, model-provider implementation, or session storage.

## Model-context behavior

Bcode does not inject every skill body into every model request.

Flow:

1. Index compact summaries at startup or on demand.
2. Inject a bounded metadata catalog into dynamic system context when enabled.
3. Match or list summaries without reading large bodies.
4. Lazy-load full instructions only when a skill is activated or described.
5. Inject only the context of the skill a turn invokes. The instructions of a skill that is merely
   active reach clients, not the model.
6. Enforce `max_context_bytes` for skill context when explicitly configured.
7. Include provenance in injected context and session events.

* Invoked skill turns capture provider-neutral execution options at admission time. A model-only
  skill policy preserves the invocation's reasoning effort and summary, while an explicit skill
  `thinking_effort` overrides the invocation effort for that turn. Preferred-model eligibility is
  based on model-selection provenance; changing only reasoning settings does not make the model an
  explicit user selection.

## Active skills and tool rules

A skill activated in a session stays active until it is deactivated, for every client and across
daemon restarts. See [Session persistence](session-persistence-architecture.md#active-skills).

Repository skills are discovered in the session's working directory, whichever client prompts and
wherever the daemon runs, and again when that directory changes.

While a skill with tool rules is active, each tool call is judged against them. The tools a skill
names resolve through the aliases and capabilities the owning plugins report, which are loaded once
per tool catalog revision. Rules fail closed:

* A call is denied when the active skills cannot be read, or when one of them cannot be loaded, for
  example because its file is missing or malformed. The reason names the skill. Restore it or
  deactivate it to go on; a restored skill is found within seconds.
* When a skill names tools and a plugin does not list or identify its tools in time, a call that the
  rules do not deny asks, and the question names the plugin. The answer applies to that call only: it
  is not remembered, and a remembered approval does not apply. The plugin is asked again after 30
  seconds.

`allowed-tools`, `tools` and `permissions.tools` each take a block list, a list in brackets, or one
text with commas. Names are not separated by spaces alone, and patterns such as `Bash(git:*)` match
no tool; a name that matches no tool makes the skill ask about every tool. An empty list sets no
rules. A skill does not load when one of these, or a key of `permissions`, cannot be read. No skill
with the same ID from a lower-precedence source takes its place.

A permission question of a skill can be answered for good, for the tool, the active skills and the
workspace. A remembered refusal holds before anyone is asked about that tool, whether the skill, the
agent's policy or an `always_ask` turn would ask. A remembered approval only answers the question of
the skill. A turn in permission bypass evaluates neither. `bcode skill decisions` lists the
decisions, and `bcode skill clear-decisions` forgets them.

Disabling a skill in the configuration, or turning skills off, keeps it from being activated anew. A
session where it is already active keeps its tool rules and required model until it is deactivated
there, and the reason of a denial says so. The active-skills list shows such a skill, and one that
cannot be loaded, as unavailable.

## The model of a session with skills

A skill can require a model (`required_model`) or prefer one (`preferred_model`). The user's own choice
is kept apart from it: the session's history records for each model change whether the user or a skill
made it, so the model that applies follows from the user's last choice and the skills in force, also
after an attach and after a restart.

* A skill is in force while it is active, or while its turn runs when it is only invoked.
* A required model applies over the user's choice. A preferred model applies only when the user has not
  chosen a model in the session and no other skill sets one.
* When several skills in force require different models, the one that started last sets the model. When it
  ends, the one that started before it does. Invoking an active skill whose model another skill has
  replaced uses its own model for that turn.
* When no skill in force needs a model, the session is on the model that the user chose last, with its
  account, or on the configured default when there is no such choice. A message that is queued while a
  skill's turn runs is run after it, and so on that model; one that steers the turn joins it, on the
  model of the skill.
* A queued message whose execution settings cannot be stored with it (it has no recovery descriptor), as
  when the user's model is not the configured default, is refused when its turn comes if the model
  changed after it was accepted; send it again then. Setting the user's choice again at the end of a
  skill is no such change, but a new choice of the user is, and so is the model of a skill that is still
  in force. After a restart such a message waits until it is resumed.
* When a skill ends while the turn of a message is open, also one that waits for an answer or a retry
  across a restart, the turn keeps its model, and the change back is recorded once the turn has ended.
* When the provider of a skill that is still in force cannot be asked for its models, the skill keeps
  the model it needs. Only a model that no provider lists counts as unavailable.

While an active skill requires a model, or cannot be loaded, the session's model cannot be changed
unless `required_override` allows it. A model chosen then applies at once, over the skills that are
active already, and stays when they end. A model chosen during the turn of a skill that is only invoked
applies from the next turn.

The TUI names the skill next to the model while a skill sets it, and the transcript notes when a skill
sets the model and when it is given back. A skill whose model is not available is not started, and
the message names both; `required_unresolved` can let it start on the session's own model, which is
noted. When the skill that would set the model next needs one that is no longer available, the note says
so and names the model that applies instead. A change that cannot be saved is reported: a skill that
could not be deactivated for that reason stays active, and one whose turn ended does not keep its model.

## Session events and TUI visibility

Durable skill events include:

* `SkillSuggested`
* `SkillActivated`
* `SkillDeactivated`
* `SkillContextLoaded`
* `SkillInvocationFailed`

`SkillContextLoaded` includes the skill ID, source, byte count, truncation flag, and a bounded preview. The TUI renders a transcript item when context is loaded so users can verify which skill content was injected without storing the full skill body in the event log.

## Permissions and safety

Skills are prompt/context packs by default, not privileged executables.

Rules:

* The permission metadata of an active skill restricts tool calls (see [Active skills and tool rules](#active-skills-and-tool-rules)). It never grants a call that agent policy does not.
* Filesystem and shell actions still go through existing tools and agent policy.
* Skill scripts are inert resources until explicitly invoked.
* Script execution, if added, must use a dedicated permission category such as `skill.script.execute` and should ask by default.
* Discovery must canonicalize paths and reject traversal outside the skill root.
* Skill context includes the exact skill file, skill directory, and skill resource root so the model can read relative references on demand instead of Bcode eagerly inlining them.
* When applying a skill, Bcode instructs the model to resolve relative files/scripts/assets from the skill directory and to map common external tool names (`Bash`, `Read`, `Edit`, `Write`) to Bcode tools.
* Symlinks are followed by default for compatibility with Nix/Home Manager and similar config managers. Set `follow_symlinks = false` to opt out.
* For directory skills such as `skills/commit-message/SKILL.md`, Bcode infers `commit-message` from the parent directory when front matter omits `id`.
* For flat skills such as `skills/commit-message.md`, Bcode infers `commit-message` from the file stem when front matter omits `id`.
* Malformed skills produce diagnostics and are skipped, not allowed to crash startup.
* Session traces record loaded skill source, byte counts, and bounded previews.

## TUI UX

Skill commands:

```text
/skills
/skill <id>
/skill active
/skill off <id>
```

Current TUI behavior:

* `/skills` lists available skills.
* `/skill <id>` activates a skill.
* Loaded skill context produces status text and a transcript preview item.

Later enhancements:

* command palette entries
* richer skill picker modal
* active-skill status chips
* expandable skill details preview
* accept/dismiss UI for suggestions

## Performance requirements

* Use `BTreeMap`/`BTreeSet` for deterministic indexes.
* Avoid broad recursive scans outside configured source roots.
* Cache parsed summaries with file metadata or content hashes.
* Lazy-load instruction bodies and resources.
* Enforce max sizes for skill files, resource files, model-visible catalog output, and model context contribution.
* Report diagnostics instead of failing entire registry builds.

## Implementation status

Implemented:

* Skill model and registry crates.
* Folder and flat-file discovery.
* Skill summary listing and explicit activation.
* Dynamic system-context skill catalog.
* Prompt catalog configuration.
* System prompt replacement/section configuration.
* Pi-compatible `disable-model-invocation` support.
* XML-style explicit skill context injection.
* Session/TUI loaded-skill previews.

Still planned:

* Dedicated behavior tests for catalog formatting and prompt config combinations.
* Live filesystem reload/watch behavior for skill roots.
* Richer TUI expand/collapse UI for loaded skill context.
* Bundled/shared skill roots when there are concrete bundled skills to ship.
* Explicit script/resource execution flows with dedicated permission categories.
