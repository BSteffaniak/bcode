//! The model and reasoning effort of the assistant's conversations and the Ask AI cards.
//!
//! * **Per session.** A conversation's or card's choice is its Bcode session's own model and
//!   reasoning selection, so it survives restarts and shows in `bcode tui`; the app reads it back
//!   with the session's model status.
//! * **App default.** The latest choice made anywhere in the app is also saved as the app
//!   default (the review store's assistant settings record). New conversations and new card
//!   sessions get it right after their session is created and before their first message.
//!   Until one is saved, `model` and `effort` in the assistant's configuration seed it; with
//!   neither, nothing is set and Bcode's default applies.
//! * **Effort** cycles the effective model's values from the current one (else the model's
//!   default), wrapping; a value a newly chosen model does not offer is dropped.

use crate::host::{ModelCatalog, ModelOption, SessionModel};
use crate::services::ReviewServices;
use bcode_code_review_models::{
    GetReviewAssistantSettingsRequest, ReviewAssistantSettings, SaveReviewAssistantSettingsRequest,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Sessions whose model the app remembers at most.
const MAX_SESSION_MODELS: usize = 64;

/// What a model or effort choice applies to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The panel's active conversation (the app default until it has a session).
    Conversation,
    /// One session (an Ask AI card's).
    Session(String),
    /// Only the app default (a question not sent yet).
    AppDefault,
}

/// The models Bcode offers, the app default and the sessions' known models.
#[derive(Debug, Clone, Default)]
pub struct ModelState {
    /// The catalog once listed, or why listing failed.
    pub catalog: Option<Result<ModelCatalog, String>>,
    /// Whether a listing runs.
    pub listing: bool,
    /// The app default, once read.
    pub default: Option<ReviewAssistantSettings>,
    /// Whether the app default was asked for.
    pub default_asked: bool,
    /// Why reading the app default failed; it is read again when the picker opens.
    pub default_error: Option<String>,
    /// Whether a failed listing is tried again on the next poll (the panel was opened).
    pub relist: bool,
    /// Known session models, by session id.
    sessions: BTreeMap<String, SessionModel>,
    /// Order the sessions were learned in, oldest first (to bound the map).
    learned: Vec<String>,
    /// Sessions whose model is being read.
    asked: BTreeSet<String>,
    /// Sessions whose model could not be read, with why; not read again until a choice is made
    /// for them.
    unreadable: BTreeMap<String, String>,
}

impl ModelState {
    /// The known model of `session`.
    #[must_use]
    pub fn session(&self, session: &str) -> Option<&SessionModel> {
        self.sessions.get(session)
    }

    /// Whether the model of `session` is still to be read: not known, not being read, and
    /// not failed to read.
    #[must_use]
    pub fn needs_read(&self, session: &str) -> bool {
        !self.sessions.contains_key(session)
            && !self.asked.contains(session)
            && !self.unreadable.contains_key(session)
    }

    /// The model of `session` is being read.
    pub fn asking(&mut self, session: &str) {
        self.unreadable.remove(session);
        self.asked.insert(session.to_owned());
    }

    /// Why the model of `session` could not be read, when it could not.
    #[must_use]
    pub fn unreadable(&self, session: &str) -> Option<&str> {
        self.unreadable.get(session).map(String::as_str)
    }

    /// Whether `session` has a label to show: its model is known or failed to read.
    #[must_use]
    pub fn has_label(&self, session: &str) -> bool {
        self.sessions.contains_key(session) || self.unreadable.contains_key(session)
    }

    /// The model of `session` could not be read, because of `reason`.
    pub fn failed(&mut self, session: String, reason: String) {
        self.asked.remove(&session);
        self.unreadable.insert(session, reason);
        while self.unreadable.len() > MAX_SESSION_MODELS {
            self.unreadable.pop_first();
        }
    }

    /// Remember `model` as the model of `session`.
    pub fn learn(&mut self, session: String, model: SessionModel) {
        self.asked.remove(&session);
        self.unreadable.remove(&session);
        self.learned.retain(|known| *known != session);
        self.learned.push(session.clone());
        self.sessions.insert(session, model);
        while self.learned.len() > MAX_SESSION_MODELS {
            let oldest = self.learned.remove(0);
            self.sessions.remove(&oldest);
        }
    }

    /// The model id `session` asked for when Bcode lists neither it nor the model it resolved
    /// to (so its turns are likely to fail). `None` while either is unknown, or when the
    /// listing of the session's provider failed.
    #[must_use]
    pub fn unlisted(&self, session: &str) -> Option<String> {
        let known = self.session(session)?;
        let catalog = self.listed()?;
        let provider = known.model.provider.as_deref();
        let listed = |id: &str| {
            catalog
                .find_account(provider, id, known.model.account_reference.as_deref())
                .is_some()
        };
        if listed(&known.model.model_id) || known.requested.as_deref().is_some_and(listed) {
            return None;
        }
        let listing_complete = provider.map_or_else(
            || catalog.providers.iter().all(|listed| listed.models.is_ok()),
            |provider| {
                catalog
                    .providers
                    .iter()
                    .any(|listed| listed.provider == provider && listed.models.is_ok())
            },
        );
        listing_complete.then(|| {
            known
                .requested
                .clone()
                .unwrap_or_else(|| known.model.model_id.clone())
        })
    }

    /// Whether `session` runs the listed `option`: its resolved model or the id it asked for.
    #[must_use]
    pub fn runs(&self, session: &str, option: &ModelOption) -> bool {
        self.session(session).is_some_and(|known| {
            option.same_target(&known.model)
                || (option.provider == known.model.provider
                    && option.account_reference == known.model.account_reference
                    && known
                        .requested
                        .as_deref()
                        .is_some_and(|requested| option.model_id == requested))
        })
    }

    /// The listed catalog, when listing succeeded.
    #[must_use]
    pub fn listed(&self) -> Option<&ModelCatalog> {
        self.catalog
            .as_ref()
            .and_then(|catalog| catalog.as_ref().ok())
    }

    /// Bcode's default model, when known.
    #[must_use]
    pub fn bcode_default(&self) -> Option<&ModelOption> {
        self.listed()?.default.as_ref()?.as_ref().ok()
    }

    /// The model the app default names, as listed (or as recorded when not listed); `None`
    /// when it names none (Bcode's default applies).
    #[must_use]
    pub fn default_model(&self) -> Option<ModelOption> {
        let settings = self.default.as_ref()?;
        let model = settings.model_id.as_deref()?;
        Some(
            self.listed()
                .and_then(|catalog| {
                    catalog.find_account(
                        settings.provider_plugin_id.as_deref(),
                        model,
                        settings.account_reference.as_deref(),
                    )
                })
                .cloned()
                .unwrap_or_else(|| ModelOption {
                    provider: settings.provider_plugin_id.clone(),
                    account_reference: settings.account_reference.clone(),
                    model_id: model.to_owned(),
                    display_name: model.to_owned(),
                    ..ModelOption::default()
                }),
        )
    }

    /// The model and effort `session` runs with: the session's own when known, else the app
    /// default's (else Bcode's default model).
    #[must_use]
    pub fn effective(&self, session: Option<&str>) -> (Option<ModelOption>, Option<String>) {
        if let Some(model) = session.and_then(|session| self.session(session)) {
            return (Some(model.model.clone()), model.effort.clone());
        }
        let effort = self
            .default
            .as_ref()
            .and_then(|settings| settings.effort.clone());
        let model = self
            .default_model()
            .or_else(|| self.bcode_default().cloned());
        (model, effort)
    }

    /// The model chip's label for `session` (or the app default without one).
    #[must_use]
    pub fn model_label(&self, session: Option<&str>) -> String {
        if matches!(self.catalog, Some(Err(_))) {
            return "⚠ models unavailable".to_owned();
        }
        if session.is_some_and(|session| self.unreadable.contains_key(session)) {
            return "⚠ model unknown".to_owned();
        }
        // A session on Bcode's default model, with no app default chosen, says so.
        let chosen = session
            .and_then(|session| self.session(session))
            .map(|model| model.model.clone())
            .filter(|model| {
                self.default_model().is_some()
                    || !self
                        .bcode_default()
                        .is_some_and(|default| default.same_target(model))
            })
            .or_else(|| self.default_model());
        chosen.map_or_else(
            || {
                self.bcode_default().map_or_else(
                    || "Bcode's model".to_owned(),
                    |model| format!("Bcode's model ({})", label(model)),
                )
            },
            |model| label(&model).to_owned(),
        )
    }

    /// The effort chip's value for `session`, when its model has effort values.
    #[must_use]
    pub fn effort_label(&self, session: Option<&str>) -> Option<String> {
        if session.is_some_and(|session| self.unreadable.contains_key(session)) {
            return None;
        }
        let (model, effort) = self.effective(session);
        let model = model?;
        if model.effort_values.is_empty() {
            return None;
        }
        effort
            .or_else(|| model.default_effort.clone())
            .or_else(|| Some("default".to_owned()))
    }
}

/// A model's name for chips and rows.
#[must_use]
pub fn label(model: &ModelOption) -> &str {
    if model.display_name.trim().is_empty() {
        &model.model_id
    } else {
        &model.display_name
    }
}

/// The effort after `current` (else after the model's `default`) among `values`, wrapping;
/// the first value when neither is one of them. `None` when there are no values.
#[must_use]
pub fn effort_after(
    values: &[String],
    current: Option<&str>,
    default: Option<&str>,
) -> Option<String> {
    let from = current.or(default);
    let next = from
        .and_then(|from| values.iter().position(|value| value == from))
        .map_or(0, |index| (index + 1) % values.len().max(1));
    values.get(next).cloned()
}

/// The app default saved when `effort` is chosen for a target running `model`.
///
/// The latest choice names the model the effort was chosen for. The model stays unnamed when
/// the target runs Bcode's default (`bcode_default`) and `current` names no model either, so
/// the default keeps following Bcode's.
#[must_use]
pub fn default_with_effort(
    current: &ReviewAssistantSettings,
    model: &ModelOption,
    bcode_default: Option<&ModelOption>,
    effort: String,
) -> ReviewAssistantSettings {
    let follows_bcode = current.model_id.is_none()
        && bcode_default.is_some_and(|default| default.same_target(model));
    let (provider_plugin_id, model_id) = if follows_bcode {
        (None, None)
    } else {
        (model.provider.clone(), Some(model.model_id.clone()))
    };
    ReviewAssistantSettings {
        provider_plugin_id,
        account_reference: if follows_bcode {
            None
        } else {
            model.account_reference.clone()
        },
        model_id,
        effort: Some(effort),
        ..current.clone()
    }
}

/// The effort kept when switching to `model`: `effort` when the model offers it.
#[must_use]
pub fn kept_effort(model: &ModelOption, effort: Option<&str>) -> Option<String> {
    effort
        .filter(|effort| model.effort_values.iter().any(|value| value == effort))
        .map(str::to_owned)
}

/// The app default: the saved record, else the configured seed.
///
/// # Errors
///
/// * The store could not be read.
pub async fn load_default(
    services: &ReviewServices,
    repo: PathBuf,
) -> Result<ReviewAssistantSettings, String> {
    let saved = services
        .call(GetReviewAssistantSettingsRequest { repo_path: repo })
        .await
        .map_err(|error| error.message)?
        .settings;
    Ok(saved.unwrap_or_else(|| services.assistant_config().default_settings()))
}

/// Save `settings` as the app default.
///
/// # Errors
///
/// * The store could not be written.
pub async fn save_default(
    services: &ReviewServices,
    repo: &Path,
    settings: ReviewAssistantSettings,
) -> Result<ReviewAssistantSettings, String> {
    services
        .call(SaveReviewAssistantSettingsRequest {
            repo_path: repo.to_path_buf(),
            settings,
        })
        .await
        .map(|response| response.settings)
        .map_err(|error| error.message)
}

/// Give the new session `session` the app default (read now, so the latest choice applies):
/// its model, then its effort. Nothing is set when the default names neither.
///
/// # Errors
///
/// * The store could not be read.
/// * The default names an account without both a provider and a model.
/// * Bcode refused the model (the session keeps Bcode's default) or the effort (a model
///   already set stays).
pub async fn apply_default(
    services: &ReviewServices,
    repo: PathBuf,
    session: &str,
) -> Result<(), String> {
    let settings = load_default(services, repo).await?;
    if settings.account_reference.is_some()
        && (settings.provider_plugin_id.is_none() || settings.model_id.is_none())
    {
        return Err("incomplete review account selection".into());
    }
    let host = services.host();
    if let Some(model) = settings.model_id.clone() {
        host.set_session_model(
            session.to_owned(),
            settings.provider_plugin_id.clone(),
            model,
            settings.account_reference.clone(),
        )
        .await
        .map_err(|error| {
            format!(
                "could not use the model {}: {}",
                settings.model_id.unwrap_or_default(),
                error.message
            )
        })?;
    }
    if let Some(effort) = settings.effort.clone() {
        host.set_session_reasoning(session.to_owned(), Some(effort.clone()))
            .await
            .map_err(|error| format!("could not use effort {effort}: {}", error.message))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn effort_cycles_from_the_current_value_or_the_default_and_wraps() {
        let efforts = values(&["low", "medium", "high"]);
        assert_eq!(
            effort_after(&efforts, Some("low"), None).as_deref(),
            Some("medium")
        );
        assert_eq!(
            effort_after(&efforts, Some("high"), None).as_deref(),
            Some("low")
        );
        assert_eq!(
            effort_after(&efforts, None, Some("medium")).as_deref(),
            Some("high")
        );
        assert_eq!(effort_after(&efforts, None, None).as_deref(), Some("low"));
        assert_eq!(
            effort_after(&efforts, Some("max"), None).as_deref(),
            Some("low")
        );
        assert_eq!(effort_after(&[], Some("low"), None), None);
    }

    #[test]
    fn switching_models_keeps_only_an_effort_the_new_model_offers() {
        let model = ModelOption {
            effort_values: values(&["low", "high"]),
            ..ModelOption::default()
        };
        assert_eq!(kept_effort(&model, Some("high")).as_deref(), Some("high"));
        assert_eq!(kept_effort(&model, Some("medium")), None);
        assert_eq!(kept_effort(&ModelOption::default(), Some("high")), None);
    }

    #[test]
    fn an_effort_chosen_for_a_model_saves_that_model_as_the_default() {
        let a = ModelOption {
            model_id: "a".to_owned(),
            effort_values: values(&["low", "high"]),
            ..ModelOption::default()
        };
        let b = ModelOption {
            model_id: "b".to_owned(),
            effort_values: values(&["minimal", "max"]),
            ..ModelOption::default()
        };
        let default_a = ReviewAssistantSettings {
            model_id: Some("a".to_owned()),
            effort: Some("low".to_owned()),
            ..ReviewAssistantSettings::default()
        };
        let saved = default_with_effort(&default_a, &b, Some(&a), "max".to_owned());
        assert_eq!(saved.model_id.as_deref(), Some("b"));
        assert_eq!(saved.effort.as_deref(), Some("max"));
        let unnamed = ReviewAssistantSettings::default();
        let follows = default_with_effort(&unnamed, &a, Some(&a), "high".to_owned());
        assert_eq!(follows.model_id, None, "keeps following Bcode's default");
        assert_eq!(follows.effort.as_deref(), Some("high"));
        let named = default_with_effort(&unnamed, &b, Some(&a), "max".to_owned());
        assert_eq!(named.model_id.as_deref(), Some("b"));
    }

    #[test]
    fn labels_name_the_session_model_the_app_default_or_bcodes_default() {
        let mut state = ModelState::default();
        assert_eq!(state.model_label(None), "Bcode's model");
        state.catalog = Some(Ok(ModelCatalog {
            default: Some(Ok(ModelOption {
                model_id: "fake-echo".to_owned(),
                display_name: "Fake echo".to_owned(),
                effort_values: values(&["low", "high"]),
                default_effort: Some("low".to_owned()),
                ..ModelOption::default()
            })),
            providers: Vec::new(),
        }));
        assert_eq!(state.model_label(None), "Bcode's model (Fake echo)");
        assert_eq!(state.effort_label(None).as_deref(), Some("low"));
        state.default = Some(ReviewAssistantSettings {
            model_id: Some("other".to_owned()),
            ..ReviewAssistantSettings::default()
        });
        assert_eq!(state.model_label(None), "other");
        assert_eq!(
            state.effort_label(None),
            None,
            "an unlisted model offers no effort"
        );
        state.learn(
            "s1".to_owned(),
            SessionModel {
                model: ModelOption {
                    model_id: "mine".to_owned(),
                    display_name: "Mine 模型 🚀".to_owned(),
                    ..ModelOption::default()
                },
                effort: None,
                requested: None,
            },
        );
        assert_eq!(state.model_label(Some("s1")), "Mine 模型 🚀");
        state.catalog = Some(Err("daemon down".to_owned()));
        assert_eq!(state.model_label(Some("s1")), "⚠ models unavailable");
    }
}
