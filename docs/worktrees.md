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
config_source = "main" # main | new_worktree
```

Relative `worktree.root` values resolve from the repository root.

Setup files (`worktree.config.toml`, `worktree.config.ts`, and nested directory variants) run once
per relative path, regardless of how many other worktrees lie inside the repository. Setup files in
other linked worktrees are ignored. `config_source` controls whether setup files from the newly
created worktree may run:

* `main` (default) reads setup files only from the main worktree. Setup files that differ in the
  new worktree or exist only on its branch are ignored, so creating a worktree from another branch
  never runs unseen setup commands.
* `new_worktree` reads setup files from the newly created worktree (taking precedence over the main
  worktree at the same relative path and running setup files present only on that branch), while
  still running setup files present only in the main worktree.

For any relative path present in both worktrees, exactly one version runs. `copy` and `symlinks`
entries always copy or link from the main worktree into the new worktree.

With `direnv_allow = true` under `[worktree.setup]`, Bcode runs `direnv allow` for the `.envrc` of a
new worktree. It trusts a file inside that worktree and a symbolic link to the `.envrc` of the main
worktree, such as one that `symlinks = [".envrc"]` in the setup config creates. It leaves a link to
anywhere else alone and says so. It never trusts an `.envrc` in a directory above.

### When setup fails

A failed setup step, such as a setup file that cannot be read, a command that fails or a `direnv` that
is not installed, does not undo the worktree. Neither does a failing `post-checkout` hook. `worktree create`, the agent tool and the TUI report the worktree and its branch, with
a warning that names the step, and JSON output has `"setup_failed": true`. Steps after the failed one
do not run, except for `direnv allow`. The warning names a setup command by its file and position, and
leaves out its text and what it printed: run the command in the worktree to see why it failed.

Work that starts unattended needs the setup. A delegated child, `bcode feedback fix` and Blims task
work do not start in such a worktree. They fail with the same reason and name the worktree, which
stays.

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

### Sessions in a worktree that is removed

The daemon removes worktrees for the command line, the agent tool and the TUI alike. Before it does,
it looks at every session whose directory is the worktree or below it, whatever directory you run the
command in:

* A session that works, waits for an answer, runs a background command or is open in a client blocks
  the removal, also with `--force`. So does one that another Bcode process has in use. The message
  names the session and says how to stop it. After a background command has ended, it can take a
  while until Bcode notices, for example when its plugin does not answer.
* An idle or finished session, such as the finished child of a delegation, does not block. It stays
  readable but loses its directory, so the command line and the TUI name these sessions and ask first.
  `--yes` answers that question in advance. The agent tool, which its permission covers, names them in
  its result.
* When the sessions cannot be determined, because the session catalog cannot be read, nothing is
  removed and the message says why. The same holds while a session is in use whose own metadata cannot
  be read, as that of a newer Bcode version, because its directory is unknown then. When nobody uses
  such a session, the removal goes on and names it, because it may have lost its directory. A
  background command that no running Bcode process follows does not count as use there.

A removal waits up to a minute while a worktree is being created in the same repository. After such a
wait it checks again, without `--force`, that no work would be lost. The deletion itself can take
minutes and does not hold up anything else. The sessions are checked for the last time directly before
it: do not start one in the worktree while it is being deleted.

With the bundled worktree plugin disabled, `bcode worktree remove` always needs `--yes`, and names the
idle sessions after the removal.

## TUI

The command palette includes:

* `List Worktrees`
* `Create Session Worktree` moves the current session into the new worktree. From a draft without a
  session, it opens a new session there.
* `Attach Worktree`
* `Remove Worktree` removes the chosen worktree. When idle sessions lose their directory, it names them
  and waits until you choose the worktree again.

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
