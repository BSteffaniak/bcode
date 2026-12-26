# Worktrees

Bcode can create and manage Git worktrees as isolated workspaces for sessions and agent work.

## Defaults

By default, Bcode creates worktrees under the repository root:

```text
.bcode/worktrees/<slug>
```

New branches default to:

```text
bcode/<slug>
```

The slug keeps the ASCII letters, digits, `-`, `_` and `.` of the name. A name with other letters,
such as `修正`, or with nothing usable, such as `---`, also gets a short digest of the name
(`worktree-<digest>`). Different names of this kind get different directories, and the same name
always gets the same one.

The default base ref strategy is `auto`:

* New standalone/new-session worktrees prefer the repository default branch when it can be resolved.
* Existing-session flows can choose `head` when the intent is to fork current local work.
* If default branch resolution fails, Bcode falls back to the current checkout.

## Configuration

Bcode reads repo-local config from both:

```text
<repo>/bcode.toml
<repo>/.bcode/bcode.toml
```

These are merged with global config, environment config, and CLI overrides. Later layers win.

```toml
[worktree]
root = ".bcode/worktrees"
branch_prefix = "bcode/"
base_ref = "auto" # auto | default_branch | head

[worktree.setup]
enabled = true
```

Relative `worktree.root` values resolve from the repository root.

With `direnv_allow = true` under `[worktree.setup]`, Bcode runs `direnv allow` for the `.envrc` of a
new worktree. It trusts a file inside that worktree and a symbolic link to the `.envrc` of the main
worktree, such as one that `symlinks = [".envrc"]` in the setup config creates. It leaves a link to
anywhere else alone and says so. It never trusts an `.envrc` in a directory above.

## CLI

```bash
bcode worktree list
bcode worktree create my-task
bcode worktree create my-task --session <session-id>
bcode worktree create my-task --new-session
bcode worktree create my-task --revision <commit> --detach
bcode -n --worktree my-task
bcode worktree attach <session-id> <path>
bcode worktree remove <path>
```

A relative path, also in `--path`, starts at the directory in which you run the command. The daemon
runs elsewhere, so the client sends it absolute paths and the daemon refuses relative ones.

`bcode --worktree <name>` and `worktree create` print what setup left undone, such as an `.envrc` that is
not trusted, as warnings on standard error.

`remove` also clears the registration of a worktree whose directory you deleted yourself. It refuses
when a commit there is on no branch or tag, or when a Git operation such as a rebase is unfinished
there, unless you pass `--force`.

## TUI

The command palette includes:

* `List Worktrees`
* `Create Session Worktree` moves the current session into the new worktree. From a draft without a
  session, it opens a new session there.
* `Attach Worktree`
* `Remove Worktree`

Slash commands are also available:

```text
/worktree
/worktree list
/worktree create my-task
/worktree attach ../path
```

If `worktree.config.toml` exists, Bcode applies worktree setup automatically after creation.
The setup engine is integrated into Bcode; user-facing output remains Bcode worktree output.

## Agent tools

The bundled worktree plugin exposes:

* `worktree.list`
* `worktree.create`
* `worktree.remove`

Relative paths start at the `cwd` argument, which defaults to the working directory of the session.

Create/remove run through Bcode's permission model because they mutate Git/filesystem state and may run setup commands.
