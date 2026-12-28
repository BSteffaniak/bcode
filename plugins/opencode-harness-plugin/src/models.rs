//! Optional `harness-models/v1` service: the models that `OpenCode` offers, and a session that
//! starts with one of them.
use crate::server::{OpenCodeError, Server};
use crate::{OpenCodeHarness, config::Config, failure};
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessModel, HarnessModelEvidence, HarnessModelsRequest,
    HarnessModelsRequestKind, HarnessModelsResponse, HarnessModelsResponseKind,
    HarnessSessionTarget, MAX_HARNESS_MODELS,
};
use bcode_plugin_sdk::ProductInvocationContext;
use bmux_plugin_sdk::author;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// How long the list may be empty. The first start of `OpenCode` on a busy machine takes a while.
const PATIENCE: Duration = Duration::from_secs(10);
/// How long the list of models stays the same before it counts as complete.
const UNCHANGED: Duration = Duration::from_millis(500);

/// A model as `OpenCode` writes it: `provider/model`, or `provider/model#variant`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRef {
    provider: String,
    model: String,
    variant: Option<String>,
}

impl std::fmt::Display for ModelRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.provider, self.model)?;
        self.variant
            .as_ref()
            .map_or(Ok(()), |variant| write!(f, "#{variant}"))
    }
}

impl ModelRef {
    fn parse(text: &str) -> Option<Self> {
        let (provider, rest) = text.split_once('/')?;
        let (model, variant) = rest
            .split_once('#')
            .map_or((rest, None), |(model, variant)| (model, Some(variant)));
        (!provider.is_empty() && !model.is_empty() && variant != Some("")).then(|| Self {
            provider: provider.to_owned(),
            model: model.to_owned(),
            variant: variant.map(str::to_owned),
        })
    }

    /// Read a model reference of `OpenCode`'s API.
    #[must_use]
    pub fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            provider: value["providerID"].as_str()?.to_owned(),
            model: value["id"].as_str()?.to_owned(),
            // OpenCode's name for no variant.
            variant: value["variant"]
                .as_str()
                .filter(|variant| *variant != "default")
                .map(str::to_owned),
        })
    }

    /// The model reference for `OpenCode`'s API.
    #[must_use]
    pub fn to_value(&self) -> Value {
        let mut value = json!({ "providerID": self.provider, "id": self.model });
        if let Some(variant) = &self.variant {
            value["variant"] = json!(variant);
        }
        value
    }

    /// Whether `listed`, an entry of `OpenCode`'s list, is this model and has its variant.
    fn is_listed_as(&self, listed: &Value) -> bool {
        listed["providerID"] == *self.provider
            && listed["id"] == *self.model
            && listed["enabled"] != false
            && self.variant.as_ref().is_none_or(|variant| {
                listed["variants"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|known| known["id"] == **variant)
            })
    }

    /// The model called `text`, if `OpenCode` offers it in `directory`. `OpenCode` itself takes any
    /// name and only fails at the next turn.
    ///
    /// # Errors
    /// * `Rejected` if it does not offer that model.
    /// * `Disconnected` if the server is gone.
    pub fn find(server: &Server, directory: &str, text: &str) -> Result<Self, OpenCodeError> {
        let model = Self::parse(text).ok_or(OpenCodeError::Rejected)?;
        let is_listed = |models: &[Value]| models.iter().any(|listed| model.is_listed_as(listed));
        if is_listed(&listed(server, directory, is_listed)?) {
            Ok(model)
        } else {
            Err(OpenCodeError::Rejected)
        }
    }
}

/// The models in `OpenCode`'s list, and `also` if it takes that one.
fn read_models(listed: &[Value], also: Option<&str>) -> Vec<HarnessModel> {
    let entry = |model_id: String, value: &Value| {
        let name = value["name"]
            .as_str()
            .unwrap_or(&model_id)
            .trim()
            .to_owned();
        let model = HarnessModel {
            display_name: if name.is_empty() {
                model_id.clone()
            } else {
                name
            },
            description: value["providerID"].as_str().map(str::to_owned),
            model_id,
        };
        model.validate().is_ok().then_some(model)
    };
    let asked = also.and_then(ModelRef::parse).and_then(|model| {
        let value = listed.iter().find(|value| model.is_listed_as(value))?;
        entry(model.to_string(), value)
    });
    let mut models: Vec<HarnessModel> = asked.into_iter().collect();
    for value in listed.iter().filter(|value| value["enabled"] != false) {
        if models.len() >= MAX_HARNESS_MODELS {
            break;
        }
        let Some(model) = ModelRef::from_value(value) else {
            continue;
        };
        let id = model.to_string();
        if !models.iter().any(|known| known.model_id == id) {
            models.extend(entry(id, value));
        }
    }
    models
}

/// The models that `OpenCode` offers in `directory`, as its API lists them.
///
/// # Errors
/// * `Disconnected` if the server is gone or does not load its configuration in time.
pub fn list(server: &Server, directory: &str) -> Result<Vec<Value>, OpenCodeError> {
    listed(server, directory, |_| false)
}

/// The list of models once it is `enough` or complete. `OpenCode` lists its own models first, and
/// those of the user's configuration a moment later.
fn listed(
    server: &Server,
    directory: &str,
    enough: impl Fn(&[Value]) -> bool,
) -> Result<Vec<Value>, OpenCodeError> {
    server.agents(directory)?;
    let mut last = (Instant::now(), Vec::new());
    match server.settled("/api/model", directory, PATIENCE, |models| {
        if last.1 != models {
            last = (Instant::now(), models.to_vec());
        }
        let is_complete = !models.is_empty() && last.0.elapsed() >= UNCHANGED;
        (is_complete || enough(models)).then(|| models.to_vec())
    }) {
        Err(OpenCodeError::Rejected) => Ok(Vec::new()),
        result => result,
    }
}

impl OpenCodeHarness {
    /// Serve one admitted `harness-models/v1` request.
    ///
    /// # Errors
    /// * Fails once the plugin is released, or if the response would violate the contract. Native
    ///   failures are answers.
    pub fn serve_models(
        &self,
        request: &HarnessModelsRequest,
        context: &ProductInvocationContext,
    ) -> author::Result<HarnessModelsResponse> {
        self.refuse_released()?;
        let kind = self
            .invoke_models(request, context)
            .unwrap_or_else(|error| HarnessModelsResponseKind::Failure {
                response: failure(error),
            });
        let response = HarnessModelsResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request.request_id.clone(),
            instance_id: request.instance.instance_id.clone(),
            kind,
        };
        response.validate_for(request).map_err(|_| {
            author::Error::service("invalid_response", "Model response violates contract")
        })?;
        Ok(response)
    }

    fn invoke_models(
        &self,
        request: &HarnessModelsRequest,
        context: &ProductInvocationContext,
    ) -> Result<HarnessModelsResponseKind, OpenCodeError> {
        let config = Config::from_context(context)?;
        config.validate_instance(&request.instance)?;
        match &request.kind {
            HarnessModelsRequestKind::DiscoverModels { also } => {
                let offer = self.offer(&request.instance, &config)?;
                Ok(HarnessModelsResponseKind::Models {
                    native_version: offer.version,
                    models: read_models(&offer.models, also.as_deref()),
                })
            }
            HarnessModelsRequestKind::OpenSelected { open, selection } => {
                let (binding, effective_model_id) =
                    self.open(&request.instance, open, Some(selection), &config)?;
                Ok(HarnessModelsResponseKind::Selected {
                    target: HarnessSessionTarget::Confirmed { session: binding },
                    evidence: HarnessModelEvidence {
                        requested_model_id: selection.model_id.clone(),
                        effective_model_id,
                    },
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_are_listed_once_and_a_variant_when_it_is_asked_for() {
        let listed = [
            json!({"providerID": "a", "id": "x/y", "name": "XY", "enabled": true,
                "variants": [{"id": "high"}]}),
            json!({"providerID": "a", "id": "off", "name": "Off", "enabled": false}),
        ];
        let ids = |also| {
            read_models(&listed, also)
                .into_iter()
                .map(|model| model.model_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(None), ["a/x/y"]);
        assert_eq!(ids(Some("a/x/y")), ["a/x/y"]);
        assert_eq!(ids(Some("a/x/y#high")), ["a/x/y#high", "a/x/y"]);
        for unknown in ["a/x/y#low", "a/off", "b/x", "x", "a/#high"] {
            assert_eq!(ids(Some(unknown)), ["a/x/y"], "{unknown}");
        }
    }

    #[test]
    fn a_reference_reads_back_as_it_was_written() {
        for text in ["a/b", "a/b/c", "a/b#high"] {
            let model = ModelRef::parse(text).unwrap();
            assert_eq!(model.to_string(), text);
            assert_eq!(ModelRef::from_value(&model.to_value()), Some(model));
        }
    }
}
