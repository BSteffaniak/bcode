# Choosing a model and account

Use `/model-status` in the terminal to check the current session, or the application defaults if no session is open. It shows the provider, requested and effective model IDs, account pin, auth profile and reasoning effort. **Not pinned** means no exact account was required, not that the provider is signed out.

## Choose for one launch

```sh
bcode --profile MODEL_PROFILE --model MODEL_ID_OR_ALIAS --account AUTH_PROFILE
```

Replace the placeholders and omit flags you don't need. `--profile` selects a model preset. `--model` overrides the model for the selected provider; it doesn't select a different provider. `--account` names an auth profile declared in the selected context, not a credential. It disables pool fallback. These overrides don't edit the preset.

## Change a conversation

* **Model:** Open `/model` (or `/models`). Search across sources or compare context limits, output limits, prices and access where reported. Check the source and account even when model names match. Bundled and cached listings can appear before discovery finishes; a listing isn't proof of access. Browsing doesn't sign you in. During setup, use **Sign in / Add key** if needed.
* **Account only:** Open `/auth-pool` (or `/subscriptions`). Choose **Only account** for no fallback, **Prefer account** to specify ordered fallbacks, or **Follow configuration** to reset routing. Check the scope before saving: this session, new sessions using the selected preset, or both. The model stays the same.

If the picker says **New conversation**, submit the same choice again to confirm. If another client changed the session first, review the refreshed selection and retry. Bcode doesn't replay the stale change. If a pinned account becomes unavailable, restore access or choose another account explicitly.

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

**History is narrower than picker recents.** The terminal records a completed local turn matching an exact saved startup selection. Browsing, favoriting, switching models or launching with `--profile` alone won't populate Last. Managed sessions and turns with an explicit session account reference don't qualify. A stale or ambiguous saved choice can block implicit startup; specify `--profile` rather than expecting another account to be tried.

The picker doesn't import a selection as a named configuration preset. `/model-defaults pin-last` sets a startup preference, not a new profile.
