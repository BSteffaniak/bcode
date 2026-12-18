//! Optional `harness-models/v1` service: `agy models` discovery and exact selected open.
//! Advertised models are not entitlement or proof of successful inference. Discovery and the
//! native open run without holding plugin state.
use crate::transport::{AcpError, probe_version, run_bounded_cli};
use crate::{AntigravityHarnessPlugin, PLUGIN_ID, config::Config, failure};
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessModel, HarnessModelEvidence, HarnessModelsRequest,
    HarnessModelsRequestKind, HarnessModelsResponse, HarnessModelsResponseKind,
    HarnessSessionTarget, MAX_HARNESS_ID_BYTES, MAX_HARNESS_MODELS, MAX_HARNESS_TEXT_BYTES,
    MAX_HARNESS_WIRE_BYTES,
};
use bcode_plugin_sdk::prelude::{NativeServiceContext, ServiceResponse};
use std::collections::BTreeSet;

/// Parse tab-separated `<model_id>\t<display_name>` lines from `agy models` output.
/// Skips header/status lines (e.g. `Fetching available models...`) and malformed entries.
#[must_use]
pub fn parse_agy_models_output(output: &str) -> Vec<HarnessModel> {
    let mut models = Vec::new();
    let mut seen = BTreeSet::new();
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((id_part, name_part)) = line.split_once('\t') else {
            continue;
        };
        let model_id = id_part.trim();
        let display_name = name_part.trim();
        if model_id.is_empty()
            || model_id.len() > MAX_HARNESS_ID_BYTES
            || model_id.chars().any(char::is_control)
            || display_name.is_empty()
            || display_name.len() > MAX_HARNESS_TEXT_BYTES
            || display_name.chars().any(char::is_control)
        {
            continue;
        }
        if models.len() >= MAX_HARNESS_MODELS || !seen.insert(model_id.to_owned()) {
            continue;
        }
        let model = HarnessModel {
            model_id: model_id.to_owned(),
            display_name: display_name.to_owned(),
            description: None,
        };
        if model.validate().is_ok() {
            models.push(model);
        }
    }
    models
}

impl AntigravityHarnessPlugin {
    pub(crate) fn models_service(&self, context: &NativeServiceContext) -> ServiceResponse {
        if context.request.payload.len() > MAX_HARNESS_WIRE_BYTES {
            return ServiceResponse::error("invalid_request", "Model request exceeds bound");
        }
        let Ok(request) = bcode_harness_models::decode_models_request(
            &context.request.operation,
            &context.request.payload,
        ) else {
            return ServiceResponse::error("invalid_request", "Invalid model request");
        };
        if request.validate().is_err()
            || request.instance.plugin_id != PLUGIN_ID
            || request.kind.operation() != context.request.operation
        {
            return ServiceResponse::error(
                "invalid_request",
                "Model contract or operation mismatch",
            );
        }
        let result = self.invoke_models(&request, context).map_err(failure);
        let response = HarnessModelsResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request.request_id.clone(),
            instance_id: request.instance.instance_id.clone(),
            kind: result.unwrap_or_else(|response| HarnessModelsResponseKind::Failure { response }),
        };
        if response.validate_for(&request).is_err() {
            return ServiceResponse::error("invalid_response", "Model response violates contract");
        }
        bcode_plugin_sdk::harness::harness_frame(&response).unwrap_or_else(|_| {
            ServiceResponse::error("invalid_response", "Model response encoding failed")
        })
    }

    fn invoke_models(
        &self,
        request: &HarnessModelsRequest,
        context: &NativeServiceContext,
    ) -> Result<HarnessModelsResponseKind, AcpError> {
        let configuration = Config::from_context(context)?;
        configuration.validate_instance(&request.instance)?;
        match &request.kind {
            HarnessModelsRequestKind::DiscoverModels => {
                if let Some((native_version, models)) = self
                    .state
                    .lock()
                    .ok()
                    .and_then(|state| state.cached_models(&request.instance))
                {
                    return Ok(HarnessModelsResponseKind::Models {
                        native_version,
                        models,
                    });
                }
                let launch = self.native_launch(
                    &request.instance,
                    configuration.auth_working_directory(&request.instance),
                )?;
                let native_version =
                    match configuration.instances.get(&request.instance.instance_id) {
                        Some(selected) => selected.exact_version.clone(),
                        None => self
                            .state
                            .lock()
                            .ok()
                            .and_then(|state| state.cached_inspect_version(&request.instance))
                            .map_or_else(|| probe_version(&launch), Ok)?,
                    };
                let output = run_bounded_cli(&launch, &["models"])?;
                let models = parse_agy_models_output(&output);
                if let Ok(mut state) = self.state.lock() {
                    state.record_models(&request.instance, native_version.clone(), models.clone());
                }
                Ok(HarnessModelsResponseKind::Models {
                    native_version,
                    models,
                })
            }
            HarnessModelsRequestKind::OpenSelected { open, selection } => {
                let (binding, effective_model_id) =
                    self.open(&request.instance, open, Some(selection))?;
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
    fn parses_agy_models_table_and_skips_status_lines() {
        let sample = "\
Fetching available models...
gemini-4-neon-high\tGemini 4 Neon (High)
gemini-4-neon-medium\tGemini 4 Neon (Medium)
gemini-4-neon-high\tDuplicate Should Skip
not-a-model-line
";
        let models = parse_agy_models_output(sample);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].model_id, "gemini-4-neon-high");
        assert_eq!(models[0].display_name, "Gemini 4 Neon (High)");
        assert_eq!(models[1].model_id, "gemini-4-neon-medium");
        assert_eq!(models[1].display_name, "Gemini 4 Neon (Medium)");
    }
}
