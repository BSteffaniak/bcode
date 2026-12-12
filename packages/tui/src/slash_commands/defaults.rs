//! Interactive startup policy. The configuration owner validates, locks and publishes edits.
use bcode_config::preferences::{
    self, Preference, ProjectScope, SelectionPreferences, StartupMode,
};
use std::path::Path;

const USAGE: &str = "`/model-defaults ask|last|fixed|pin-last` or `/model-defaults project directory|worktree|repository`. Add `MODEL_PROFILE AUTH_PROFILE` to pin an account here, or `clear` to remove this scope's entry. Pin-last copies the last successful choice into Fixed. Changes affect future starts, not this conversation. Explicit configuration takes precedence.";

fn describe(choice: Option<&Preference>) -> String {
    match choice {
        None => "not set".into(),
        Some(Preference::Legacy) => "previous startup selection (if present)".into(),
        Some(Preference::Exact(choice)) => format!(
            "{} / {} · {}",
            choice.provider_plugin_id,
            choice.model_id,
            choice
                .auth_profile
                .as_deref()
                .unwrap_or("configured source")
        ),
        Some(Preference::Account {
            model_profile,
            provider_plugin_id,
            model_id,
            auth_profile,
        }) => format!(
            "{provider_plugin_id} / {model_id} · profile: {model_profile} · only account: {auth_profile}"
        ),
        Some(Preference::Partial {
            provider_plugin_id,
            model_id,
            model_profile,
            ..
        }) => format!(
            "{provider_plugin_id} / {} · profile: {} (requires a unique match)",
            model_id.as_deref().unwrap_or("unspecified"),
            model_profile.as_deref().unwrap_or("unspecified")
        ),
    }
}

fn summary(state: &SelectionPreferences, cwd: &Path) -> String {
    let project = state.project_scope.key(cwd).map_or_else(
        |_| "scope unavailable here".into(),
        |key| describe(state.projects.get(&key)),
    );
    format!(
        "### Startup defaults\n\nPolicy: {:?}\n\n* Fixed: {}\n* Last: {}\n* Exact project slot ({:?}): {project}\n\n{USAGE}",
        state.mode,
        describe(state.fixed.as_ref()),
        describe(state.last.as_ref()),
        state.project_scope
    )
}

fn edit(
    state: &mut SelectionPreferences,
    cwd: &Path,
    args: &[&str],
    pin: Option<Preference>,
) -> Result<(), String> {
    state.mode = match args {
        ["ask"] => StartupMode::Ask,
        ["last"] => StartupMode::Last,
        ["fixed"] => StartupMode::Fixed,
        ["pin-last"] => {
            state.fixed = Some(
                state
                    .last
                    .clone()
                    .ok_or("No successful choice to pin yet")?,
            );
            StartupMode::Fixed
        }
        ["project", scope, tail @ ..] => {
            let scope = match *scope {
                "directory" => ProjectScope::Directory,
                "repository" => ProjectScope::Repository,
                "worktree" => ProjectScope::Worktree,
                _ => return Err(USAGE.into()),
            };
            let key = scope.key(cwd)?;
            match tail {
                [] => {}
                ["clear"] => {
                    state.projects.remove(&key);
                }
                [_, _] => {
                    state.projects.insert(key, pin.ok_or(USAGE)?);
                }
                _ => return Err(USAGE.into()),
            }
            state.project_scope = scope;
            StartupMode::PerProject
        }
        _ => return Err(USAGE.into()),
    };
    Ok(())
}

/// Inspect or edit startup preferences away from the terminal runtime thread.
pub(super) async fn command(cwd: &Path, args: &[&str]) -> String {
    let cwd = cwd.to_owned();
    let args: Vec<_> = args.iter().map(|s| (*s).to_owned()).collect();
    tokio::task::spawn_blocking(move || {
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        if args.is_empty() {
            return preferences::load().map(|state| summary(&state, &cwd));
        }
        // Resolve the preset before taking the writer lock: config loading may
        // itself read preferences. Launch revalidates the account and model.
        let pin = if let ["project", _, profile, account] = args.as_slice() {
            let config =
                bcode_config::load_config().map_err(|_| "Could not load model profiles.")?;
            Some(Preference::account(&config, profile, account)?)
        } else {
            None
        };
        let mut result = String::new();
        preferences::update(|state| {
            edit(state, &cwd, &args, pin)?;
            result = summary(state, &cwd);
            Ok(())
        })?;
        Ok(result)
    })
    .await
    .map_or_else(
        |_| {
            "Could not finish the defaults operation. Check /model-defaults before retrying.".into()
        },
        |result| result.unwrap_or_else(|error| format!("Startup defaults: {error}")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_history_and_unknown_scope_do_not_change_preferences() {
        let mut prefs = SelectionPreferences::default();
        let before = prefs.clone();
        for args in [
            &["pin-last"][..],
            &["project", "unknown"],
            &["ask", "extra"],
        ] {
            assert!(edit(&mut prefs, Path::new("."), args, None).is_err());
            assert_eq!(prefs, before);
        }
    }

    #[test]
    fn directory_pin_is_visible_and_clear_keeps_other_entries() {
        let cwd = Path::new(".");
        let mut prefs = SelectionPreferences::default();
        let key = ProjectScope::Directory.key(cwd).unwrap();
        let pin = Preference::Account {
            model_profile: "coding".into(),
            provider_plugin_id: "example".into(),
            model_id: "model".into(),
            auth_profile: "work".into(),
        };
        edit(
            &mut prefs,
            cwd,
            &["project", "directory", "coding", "work"],
            Some(pin.clone()),
        )
        .unwrap();
        prefs
            .projects
            .insert(ProjectScope::Directory.key(Path::new("..")).unwrap(), pin);
        assert!(summary(&prefs, cwd).contains("only account: work"));
        edit(&mut prefs, cwd, &["project", "directory", "clear"], None).unwrap();
        assert!(!prefs.projects.contains_key(&key));
        assert_eq!(prefs.projects.len(), 1);
    }

    #[test]
    fn changing_policy_preserves_history_and_pin() {
        let mut prefs = SelectionPreferences::default();
        let fixed = prefs.fixed.clone();
        edit(&mut prefs, Path::new("."), &["project", "directory"], None).unwrap();
        assert_eq!(prefs.mode, StartupMode::PerProject);
        assert_eq!(prefs.project_scope, ProjectScope::Directory);
        edit(&mut prefs, Path::new("."), &["ask"], None).unwrap();
        assert_eq!(prefs.mode, StartupMode::Ask);
        assert_eq!(prefs.fixed, fixed);
        assert!(prefs.last.is_none());
    }
}
