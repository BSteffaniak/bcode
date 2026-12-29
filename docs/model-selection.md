# Choosing a model and account

Use `/model-status` in the terminal to check the current session, or the application defaults if no session is open. It shows the provider, requested and effective model IDs, account pin, auth profile and reasoning effort. **Not pinned** means no exact account was required, not that the provider is signed out.

## Choose for one launch

```sh
bcode --profile MODEL_PROFILE --model MODEL_ID_OR_ALIAS --account AUTH_PROFILE
```

Replace the placeholders and omit flags you don't need. `--profile` selects a model preset. `--model` overrides the model for the selected provider; it doesn't select a different provider. `--account` names an auth profile declared in the selected context, not a credential. It disables pool fallback. These overrides don't edit the preset. They also work while a Bcode server already runs: they count for this command, and the other sessions keep their settings.

## Change a conversation

* **Model:** Open `/model` (or `/models`). Search across sources or compare context limits, output limits, prices and access where reported. Check the source and account even when model names match. Bundled and cached listings can appear before discovery finishes; a listing isn't proof of access. Browsing doesn't sign you in. During setup, use **Sign in / Add key** if needed.
* **Account only:** Open `/auth-pool` (or `/subscriptions`). Choose **Only account** for no fallback, **Prefer account** to specify ordered fallbacks, or **Follow configuration** to reset routing. Check the scope before saving: this session, new sessions using the selected preset, or both. The model stays the same.

The models that an external agent (Claude Code, Codex and others) listed last appear at once, and Bcode asks the agent again behind them; the selection stays where it is. A selected model that the agent does not offer any more stays visible as unavailable. Such a list belongs to the agent's program and account: after an update or for another account it is not used. You can choose from it right away. Whether the model is still offered is checked when the agent starts.

**New conversation** on a model means that it runs in another agent than this conversation, so Enter opens a new one. Inside a conversation only its own model is selected for you; to use another one, select it or search for it. The conversation that you leave stays in Sessions.

You can write as soon as the conversation is open, also while the agent still starts. A message that you send then waits below (**sent when the agent is ready**) and goes out once. The keys that edit or cancel a queued message (`tui.queue.edit`, `tui.queue.cancel`) take it back. If the agent does not start, or refuses a message, the reason is shown and your text is back in the composer. Without an agent nothing is sent until you choose again with `/model`.

**Open with this model:** press F3 on a model to let `bcode` open with it from now on, and F3 again to be asked each time.

If another client changed the session first, review the refreshed selection and retry. Bcode doesn't replay the stale change. If a pinned account becomes unavailable, restore access or choose another account explicitly.

## Set startup defaults

`/model-defaults` shows the policy, fixed choice, last successful choice and exact project entry. Changes affect future starts, not the current conversation. Explicit configuration, an active context or invocation overrides take precedence over saved preferences.

| Command | When no explicit selection takes precedence |
| --- | --- |
| `/model-defaults ask` | Require an explicit choice. Chat startup can stop and request `--profile`; this isn't an automatic picker. |
| `/model-defaults last` | Use the last recorded successful interactive choice. |
| `/model-defaults pin-last` | Copy that choice into Fixed and switch to it. Requires recorded history. |
| `/model-defaults fixed` | Use the existing fixed choice, not the highlighted model. |
| `/model-defaults project directory` | Record future eligible choices for the current directory. Substitute `worktree` for one checkout or `repository` to share across linked worktrees. |

Project lookup checks directories from nearest outward. At the checkout root it checks the directory, then worktree, then repository before broader parent directories. Changing the recording scope doesn't erase older matches.

To pin an account for this directory, run `/model-defaults project directory MODEL_PROFILE AUTH_PROFILE`. Use `/model-defaults project directory clear` to remove that entry. Replace `directory` with `worktree` or `repository` for those scopes. Pinning requires a compatible configured model profile and disables pool fallback.

**History is narrower than picker recents.** A successful local turn can record a compatible same-route model change. Browsing, favoriting and selecting without completing a turn do not update Last. A stale or ambiguous saved choice can block implicit startup; specify `--profile` rather than expecting another account to be tried.

## Add or reconnect an account

For a registered provider that supports vault enrollment, use `bcode auth login openai --profile work --account-action add` for a new profile. Use `--account-action reconnect` to restore the same account without changing its routing policy. Add refuses to overwrite an occupied profile.

## Import a preset

Run `/preset-import active NAME` to review the active configuration or `/preset-import profile PROFILE NAME` for a configured profile. Follow the confirmation prompt or use `/preset-import cancel`. Importing doesn't change the live selection or rewrite the source configuration. `/model-defaults pin-last` sets a startup preference, not a new profile.
