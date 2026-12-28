//! Bounded native initialize metadata, exact pre-prompt model selection, mid-session model
//! control between foreground turns, and permission-mode control also during them.
use crate::{ClaudeClient, ControlRequest, Error, PermissionMode, Refusal};
use serde_json::Value;
use std::collections::BTreeSet;

/// Native-advertised metadata is not an account-access guarantee.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeModel {
    /// The key that selects this model.
    pub value: String,
    pub display_name: String,
    pub description: Option<String>,
}

/// Correlated `set_model` success; effective identity is retained only when reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeModelSelection {
    pub requested: String,
    pub effective: Option<String>,
}

/// Native protocol capability; unparseable version output retains strict identity matching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelSelectionContract {
    ExactIdentity,
    AdvertisedAliasResolution,
}
impl ModelSelectionContract {
    pub(crate) fn for_version(version: &str) -> Self {
        // This native stream-json contract reports the resolved next-turn model in
        // the correlated set_model success payload. It is not inference evidence. Any
        // well-formed release keeps that contract, so updating Claude Code does not break
        // choosing a model by its advertised alias; unparseable output stays strict.
        if crate::is_tested_version(version) || crate::parse_version(version.as_bytes()).is_ok() {
            Self::AdvertisedAliasResolution
        } else {
            Self::ExactIdentity
        }
    }
}

const MAX_MODELS: usize = 128;
const MAX_ID: usize = 256;
const MAX_TEXT: usize = 64 * 1024;

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_ID
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

/// Decode a complete initialize model snapshot without assuming account entitlement.
/// # Errors
/// Missing/unknown schema, duplicate keys or excess metadata fail closed (never truncate).
pub fn available_models(initialize: &Value) -> Result<Vec<NativeModel>, Error> {
    let models = initialize
        .get("models")
        .and_then(Value::as_array)
        .ok_or(Error::Protocol)?;
    if models.len() > MAX_MODELS {
        return Err(Error::Capacity);
    }
    let mut unique = BTreeSet::new();
    let mut result = Vec::with_capacity(models.len());
    for model in models {
        let value = model
            .get("value")
            .and_then(Value::as_str)
            .ok_or(Error::Protocol)?;
        let name = model
            .get("displayName")
            .and_then(Value::as_str)
            .ok_or(Error::Protocol)?;
        let description = match model.get("description") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) if value.len() <= MAX_TEXT => Some(value.clone()),
            _ => return Err(Error::Protocol),
        };
        if !valid_id(value)
            || name.trim().is_empty()
            || name.len() > MAX_TEXT
            || !unique.insert(value)
        {
            return Err(Error::Protocol);
        }
        result.push(NativeModel {
            value: value.into(),
            display_name: name.into(),
            description,
        });
    }
    Ok(result)
}

#[cfg(test)]
fn selection_response(requested: &str, response: &Value) -> Result<NativeModelSelection, Error> {
    selection_response_with_contract(
        requested,
        response,
        ModelSelectionContract::ExactIdentity,
        false,
    )
}

fn selection_response_with_contract(
    requested: &str,
    response: &Value,
    contract: ModelSelectionContract,
    advertised: bool,
) -> Result<NativeModelSelection, Error> {
    if !response.is_object() {
        return Err(Error::Protocol);
    }
    // Native route aliases are simple identifiers; concrete Claude IDs are not aliases.
    // The native success contract, not a guessed alias->version table, owns resolution.
    let native_alias = advertised
        && valid_id(requested)
        && requested.bytes().all(|byte| byte.is_ascii_alphabetic());
    let effective = match response.get("model") {
        None => None,
        Some(Value::String(model)) if model == requested => Some(model.clone()),
        Some(Value::String(model))
            if contract == ModelSelectionContract::AdvertisedAliasResolution
                && native_alias
                && is_full_model_id(model) =>
        {
            Some(model.clone())
        }
        _ => return Err(Error::Protocol),
    };
    Ok(NativeModelSelection {
        requested: requested.into(),
        effective,
    })
}

/// What a native error answer means. Releases that give no `error_code` only say it in words.
pub fn refusal(body: &Value) -> Refusal {
    let text = |key| body.get(key).and_then(Value::as_str);
    let unknown = text("error_code").map_or_else(
        || {
            text("error").is_some_and(|error| {
                error.starts_with("Model ")
                    && (error.contains(" not found")
                        || error.contains(" is not a recognized model id"))
            })
        },
        |code| matches!(code, "not_found" | "not_recognized"),
    );
    if unknown {
        Refusal::UnknownModel
    } else {
        Refusal::Other
    }
}

/// Whether `model` is the full ID of a model, such as `claude-haiku-5-5`, which Claude Code also takes
/// when it does not list it.
#[must_use]
pub fn is_full_model_id(model: &str) -> bool {
    valid_id(model)
        && model.starts_with("claude-")
        && model
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && model.split('-').all(|part| !part.is_empty())
        && model.bytes().any(|byte| byte.is_ascii_digit())
}

impl ClaudeClient {
    /// Ask the native side for a model that its list does not have, before any user prompt.
    ///
    /// Claude Code lists short names, and also takes the full IDs of models. For an ID that it does
    /// not list, it asks its API with a request of one token to that model, which counts like any
    /// other. Only a full ID is asked for; anything else means no. Only an answer that names exactly
    /// that ID means yes. Any other successful answer means no, as does Claude Code's word that
    /// there is no such model.
    ///
    /// The transport keeps the model it was last asked for, so use one that is for discovery.
    /// # Errors
    /// Not control-ready, a prompt already submitted, or an uncertain transport outcome. Also
    /// [`Refusal::Other`] when Claude Code could not find out, for example because of a rate limit;
    /// it may tell later.
    pub async fn takes_unlisted_model(&self, model: &str) -> Result<bool, Error> {
        if !is_full_model_id(model) {
            return Ok(false);
        }
        if !self.is_control_ready() || !self.is_before_first_prompt() {
            return Err(Error::InvalidConfiguration(
                "model selection requires pre-prompt custody",
            ));
        }
        match self.request_model(model).await {
            Ok(response) => Ok(response.get("model").and_then(Value::as_str) == Some(model)),
            Err(Error::Refused(Refusal::UnknownModel)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Select an advertised key, or the full ID of a model, on this initialized transport before
    /// any user prompt.
    /// The caller must retain exclusive custody until this operation completes. Native
    /// advertised route aliases use only the verified native acknowledgment contract;
    /// no catalog alias resolution, unknown-key fallback, retry or inference is performed, except
    /// that Claude Code checks an unlisted ID with a request of one token to that model.
    /// # Errors
    /// Not control-ready or a prompt already submitted, missing discovery, unknown model, native
    /// rejection (`Refused`), mismatched effective model or uncertain transport outcome.
    /// A failure terminates this transport so it cannot later submit with a native default.
    pub async fn select_model_before_prompt(
        &self,
        initialize: &Value,
        model: &str,
    ) -> Result<NativeModelSelection, Error> {
        let result = async {
            if !self.is_before_first_prompt() {
                return Err(Error::InvalidConfiguration(
                    "model selection requires pre-prompt custody",
                ));
            }
            self.set_known_model(&available_models(initialize)?, model)
                .await
        }
        .await;
        if result.is_err() {
            self.terminate();
        }
        result
    }

    /// Switch the native model for subsequent turns on a live session.
    ///
    /// Admitted only before the first prompt or while the next foreground turn is
    /// admissible (no active turn, unanswered callback or queued send), and only for a key
    /// in the init-advertised `models` snapshot or the full ID of a model, which Claude Code checks
    /// as in [`Self::select_model_before_prompt`]. The acknowledgment is the correlated native
    /// control response; it is not proof that a later turn used the model. A rejected or
    /// unanswered switch is reported, never retried, and does not terminate the session; a
    /// failed or timed-out write does.
    /// # Errors
    /// `InvalidConfiguration` when not control-ready, while a turn is active or for an
    /// unadvertised key that is no full ID; native rejection as `Refused`; a mismatched effective model as
    /// `Protocol`; uncertain transport outcome.
    pub async fn select_model(
        &self,
        models: &[NativeModel],
        model: &str,
    ) -> Result<NativeModelSelection, Error> {
        if !self.is_control_ready() {
            return Err(Error::InvalidConfiguration(
                "transport is not control-ready",
            ));
        }
        if !self.is_before_first_prompt() && !self.can_submit_next_turn() {
            return Err(Error::InvalidConfiguration(
                "model switching requires no active foreground turn",
            ));
        }
        self.set_known_model(models, model).await
    }

    /// Set a model of `models`, or a full ID that Claude Code itself knows.
    async fn set_known_model(
        &self,
        models: &[NativeModel],
        model: &str,
    ) -> Result<NativeModelSelection, Error> {
        if valid_id(model) && models.iter().any(|entry| entry.value == model) {
            return self.set_model(model, true).await;
        }
        if !is_full_model_id(model) {
            return Err(Error::InvalidConfiguration(
                "model is not native-advertised",
            ));
        }
        let selection = self.set_model(model, false).await?;
        // Without its name in the answer, another model could have been chosen.
        if selection.effective.is_some() {
            Ok(selection)
        } else {
            Err(Error::Protocol)
        }
    }

    async fn set_model(
        &self,
        model: &str,
        advertised: bool,
    ) -> Result<NativeModelSelection, Error> {
        let response = self.request_model(model).await?;
        selection_response_with_contract(
            model,
            &response,
            self.model_selection_contract(),
            advertised,
        )
    }

    async fn request_model(&self, model: &str) -> Result<Value, Error> {
        self.request(ControlRequest::SetModel {
            model: model.into(),
        })
        .await?
        .wait()
        .await
    }

    /// Change the native permission mode for subsequent native tool use.
    ///
    /// Returns only after the correlated native control response. Host approval policy is
    /// unchanged: native callbacks still surface as Bcode interactions.
    /// # Errors
    /// Uninitialized transport, native rejection (`Refused`) or uncertain delivery.
    pub async fn set_permission_mode(&self, mode: PermissionMode) -> Result<(), Error> {
        if !self.is_control_ready() {
            return Err(Error::InvalidConfiguration(
                "transport is not control-ready",
            ));
        }
        self.request(ControlRequest::SetPermissionMode { mode })
            .await?
            .wait()
            .await
            .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_missing_model_is_an_unknown_one() {
        // Answers of Claude Code 2.1.358 to a model that it does not list.
        for (code, error, expected) in [
            (
                Some("not_found"),
                "Model 'x' not found",
                Refusal::UnknownModel,
            ),
            (
                Some("rate_limit"),
                "API error: 429 model: x · model not changed",
                Refusal::Other,
            ),
            (
                Some("check_server_error"),
                "API error: 500 not found · model not changed",
                Refusal::Other,
            ),
            (
                Some("check_unreachable"),
                "Couldn't confirm model \"x\" with the API. Try again.",
                Refusal::Other,
            ),
            (
                Some("unavailable_for_account"),
                "Model 'x' isn't available for your account",
                Refusal::Other,
            ),
            // Without a code.
            (None, "Model 'x' not found", Refusal::UnknownModel),
            (
                None,
                "Model \"x\" is not a recognized model id. Run /model to see available models.",
                Refusal::UnknownModel,
            ),
            (
                None,
                "API error: 429 slow down · model not changed",
                Refusal::Other,
            ),
        ] {
            let mut body = json!({"subtype":"error","request_id":"1","error":error});
            if let Some(code) = code {
                body["error_code"] = code.into();
            }
            assert_eq!(refusal(&body), expected, "{body}");
        }
        assert_eq!(refusal(&json!({"subtype":"error"})), Refusal::Other);
    }

    #[test]
    fn discovery_is_exact_bounded_metadata_not_a_builtin_catalog() {
        assert!(available_models(&json!({})).is_err());
        assert_eq!(
            available_models(&json!({"models": []})).unwrap(),
            Vec::<NativeModel>::new()
        );
        let entry =
            json!({"value":"native-key","displayName":"Native","description":"Metadata only"});
        assert_eq!(
            available_models(&json!({"models":[&entry]})).unwrap()[0].value,
            "native-key"
        );
        assert!(available_models(&json!({"models":[&entry,&entry]})).is_err());
        assert!(available_models(&json!({"models":vec![entry;MAX_MODELS + 1]})).is_err());
    }

    #[test]
    fn verified_native_contract_resolves_advertised_alias_without_mapping_table() {
        fn resolve(
            requested: &str,
            response: &Value,
            advertised: bool,
        ) -> Result<NativeModelSelection, Error> {
            selection_response_with_contract(
                requested,
                response,
                ModelSelectionContract::AdvertisedAliasResolution,
                advertised,
            )
        }
        let selected = resolve("haiku", &json!({"model":"claude-haiku-5-5"}), true).unwrap();
        assert_eq!(selected.requested, "haiku");
        assert_eq!(selected.effective.as_deref(), Some("claude-haiku-5-5"));
        // No hardcoded alias/version lookup: a new native resolution remains native-owned.
        assert_eq!(
            resolve("haiku", &json!({"model":"claude-haiku-9-1-20300101"}), true)
                .unwrap()
                .effective
                .as_deref(),
            Some("claude-haiku-9-1-20300101")
        );
        assert!(resolve("haiku", &json!({"model":"claude-haiku-5-5"}), false).is_err());
        assert!(
            selection_response_with_contract(
                "haiku",
                &json!({"model":"claude-haiku-5-5"}),
                ModelSelectionContract::ExactIdentity,
                true
            )
            .is_err()
        );
        assert!(
            resolve(
                "claude-haiku-5-5",
                &json!({"model":"claude-sonnet-4-6"}),
                true
            )
            .is_err()
        );
        assert!(resolve("haiku", &json!({"model":"unrecognized-model"}), true).is_err());
        assert!(resolve("haiku", &json!({"model":"claude-"}), true).is_err());
        assert!(resolve("haiku", &json!({"model":"claude-secret url"}), true).is_err());
        assert_eq!(resolve("haiku", &json!({}), true).unwrap().effective, None);
        assert_eq!(
            ModelSelectionContract::for_version("unknown"),
            ModelSelectionContract::ExactIdentity
        );
        // Newer releases keep alias resolution; only unparseable output stays strict.
        assert_eq!(
            ModelSelectionContract::for_version("9.9.9 (Claude Code)"),
            ModelSelectionContract::AdvertisedAliasResolution
        );
        assert_eq!(
            ModelSelectionContract::for_version("wrapper 9.9.9"),
            ModelSelectionContract::ExactIdentity
        );
        for version in crate::TESTED_VERSIONS {
            assert_eq!(
                ModelSelectionContract::for_version(version),
                ModelSelectionContract::AdvertisedAliasResolution
            );
        }
    }

    #[test]
    fn acknowledgment_does_not_invent_effective_identity() {
        assert_eq!(
            selection_response("exact", &json!({})).unwrap().effective,
            None
        );
        assert_eq!(
            selection_response("exact", &json!({"model":"exact"}))
                .unwrap()
                .effective
                .as_deref(),
            Some("exact")
        );
        assert_eq!(
            selection_response("alias", &json!({})).unwrap().effective,
            None
        );
        // A concrete name without native alias-mapping proof is substitution, not evidence.
        assert!(selection_response("alias", &json!({"model":"alias-20261105"})).is_err());
        assert!(selection_response("exact", &json!({"model":"other"})).is_err());
        assert!(selection_response("exact", &Value::Null).is_err());
    }
}
