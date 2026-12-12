//! Window-local, single-use review of targets from the current configuration.
use bcode_config::startup::preset_import::{Review, Source, preview};
use bcode_config::{BcodeConfig, preferences};
use bcode_session_models::SessionId;
use std::sync::Mutex;
use uuid::Uuid;

const USAGE: &str = "Use /preset-import active NAME or /preset-import profile PROFILE NAME to preview a preset. /preset-import cancel discards the preview.";

struct Offered {
    session: Option<SessionId>,
    code: Uuid,
    review: Review,
}

#[derive(Default)]
pub(crate) struct Pending(Mutex<Option<Offered>>);

fn load() -> Result<BcodeConfig, String> {
    bcode_config::load_config().map_err(|_| "Cannot load configuration for preset import.".into())
}

impl Pending {
    /// Run only on the slash effect worker. No declarative config is ever written.
    pub(crate) fn execute(&self, message: &str, session: Option<SessionId>) -> String {
        self.run(message, session, load, |review| {
            preferences::update(|prefs| review.confirm(&load()?, &mut prefs.presets))
        })
        .unwrap_or_else(|error| format!("Preset import failed: {error}"))
    }

    fn run(
        &self,
        message: &str,
        session: Option<SessionId>,
        snapshot: impl FnOnce() -> Result<BcodeConfig, String>,
        save: impl FnOnce(Review) -> Result<(), String>,
    ) -> Result<String, String> {
        let mut pending = self.0.lock().map_err(|_| "Preset review unavailable")?;
        let previous = pending.take();
        let words = message.split_whitespace().collect::<Vec<_>>();
        let (source, name) = match words.as_slice() {
            [_, "cancel"] => return Ok("Preset review discarded.".into()),
            [_, "confirm", code] => {
                drop(pending);
                let offered = previous
                    .filter(|item| item.session == session && item.code.to_string() == *code)
                    .ok_or("No matching preset review; preview again.")?;
                let name = offered.review.name().to_owned();
                save(offered.review)?;
                return Ok(format!(
                    "Saved preset {name:?}. Active selection unchanged."
                ));
            }
            [_, "active", name] => (Source::Active, *name),
            [_, "profile", profile, name] => (Source::Profile(profile), *name),
            _ => return Ok(USAGE.into()),
        };
        let review = preview(&snapshot()?, source, name)?;
        let code = Uuid::new_v4();
        let target = serde_json::to_string_pretty(review.selection())
            .map_err(|_| "Cannot display preset target")?;
        let text = format!(
            "Review preset {:?} from {source:?} (target references only):\n{target}\nSave without switching: /preset-import confirm {code}\nDiscard: /preset-import cancel",
            review.name()
        );
        *pending = Some(Offered {
            session,
            code,
            review,
        });
        drop(pending);
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Result<BcodeConfig, String> {
        toml::from_str(
            r#"
[model]
profile = "fast"
[model.profiles.fast]
provider_plugin_id = "fixture"
model_id = "actual"
auth_profile = "mine"
[model.profiles.fast.settings]
base_url = "https://example.invalid/v1"
private = "not-for-display"
[auth.profiles.mine]
backend = "sshenv"
owner_plugin_id = "fixture"
"#,
        )
        .map_err(|e| e.to_string())
    }

    fn no_save(_: Review) -> Result<(), String> {
        panic!("unexpected writer call")
    }

    fn confirmation(pending: &Pending, command: &str) -> String {
        let text = pending.run(command, None, fixture, no_save).unwrap();
        for expected in ["fixture", "actual", "mine", "https://example.invalid/v1"] {
            assert!(text.contains(expected));
        }
        assert!(!text.contains("not-for-display"));
        let (_, rest) = text.split_once("Save without switching: ").unwrap();
        rest.lines().next().unwrap().to_owned()
    }

    #[test]
    fn explicit_confirmation_is_single_use_and_only_adds_a_preset() {
        let pending = Pending::default();
        let command = confirmation(&pending, "/preset-import profile fast work");
        let mut prefs = preferences::SelectionPreferences::default();
        pending
            .run(&command, None, fixture, |review| {
                review.confirm(&fixture()?, &mut prefs.presets)
            })
            .unwrap();
        assert_eq!(prefs.presets.remove("work").unwrap().model_id, "actual");
        assert_eq!(prefs, preferences::SelectionPreferences::default());
        assert!(pending.run(&command, None, fixture, no_save).is_err());
    }

    #[test]
    fn review_cannot_be_confirmed_in_another_session() {
        let pending = Pending::default();
        let command = confirmation(&pending, "/preset-import active work");
        assert!(
            pending
                .run(&command, Some(SessionId::new()), fixture, no_save)
                .is_err()
        );
    }

    #[test]
    fn cancelled_or_superseded_reviews_cannot_write() {
        let pending = Pending::default();
        let command = confirmation(&pending, "/preset-import active old");
        pending
            .run("/preset-import cancel", None, fixture, no_save)
            .unwrap();
        assert!(pending.run(&command, None, fixture, no_save).is_err());
        let old = confirmation(&pending, "/preset-import active old");
        confirmation(&pending, "/preset-import active new");
        assert!(pending.run(&old, None, fixture, no_save).is_err());
    }

    #[test]
    fn changed_config_and_name_conflicts_are_not_overwritten() {
        let pending = Pending::default();
        let mut prefs = preferences::SelectionPreferences::default();
        for model in ["other", "actual", "actual"] {
            let command = confirmation(&pending, "/preset-import active work");
            let before = prefs.clone();
            let result = pending.run(&command, None, fixture, |review| {
                let mut config = fixture()?;
                config.model.profiles.get_mut("fast").unwrap().model_id = Some(model.into());
                review.confirm(&config, &mut prefs.presets)
            });
            if model == "other" || !before.presets.is_empty() {
                assert!(result.is_err());
                assert_eq!(prefs, before);
            } else {
                result.unwrap();
            }
        }
    }
}
