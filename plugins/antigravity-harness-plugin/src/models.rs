//! Optional `harness-models/v1` service: `agy models` discovery and exact selected open.
//! Advertised models are not entitlement or proof of successful inference. Discovery and the
//! native open run without holding plugin state.
use crate::transport::{AcpError, probe_version, run_models};
use crate::{AntigravityHarness, config::Config, failure};
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessModel, HarnessModelEvidence, HarnessModelsRequest,
    HarnessModelsRequestKind, HarnessModelsResponse, HarnessModelsResponseKind,
    HarnessSessionTarget, MAX_HARNESS_ID_BYTES, MAX_HARNESS_MODELS, MAX_HARNESS_TEXT_BYTES,
};
use bcode_plugin_sdk::NativeServiceContext;
use bmux_plugin_sdk::author;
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

impl AntigravityHarness {
    /// Serve one admitted `harness-models/v1` request.
    ///
    /// # Errors
    /// * Fails once the plugin is released, or if the response would violate the contract. Native
    ///   failures are answers.
    pub fn serve_models(
        &self,
        request: &HarnessModelsRequest,
        context: &NativeServiceContext,
    ) -> author::Result<HarnessModelsResponse> {
        self.refuse_released()?;
        let result = self.invoke_models(request, context).map_err(failure);
        let response = HarnessModelsResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: request.request_id.clone(),
            instance_id: request.instance.instance_id.clone(),
            kind: result.unwrap_or_else(|response| HarnessModelsResponseKind::Failure { response }),
        };
        response.validate_for(request).map_err(|_| {
            author::Error::service("invalid_response", "Model response violates contract")
        })?;
        Ok(response)
    }

    fn invoke_models(
        &self,
        request: &HarnessModelsRequest,
        context: &NativeServiceContext,
    ) -> Result<HarnessModelsResponseKind, AcpError> {
        let configuration = Config::from_context(context)?;
        configuration.validate_instance(&request.instance)?;
        match &request.kind {
            HarnessModelsRequestKind::DiscoverModels { .. } => {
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
                // Asked each time: the setting and a running session may name an older `agy`.
                let native_version = probe_version(&launch)?;
                let output = run_models(&launch)?;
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

    #[cfg(unix)]
    #[test]
    fn models_are_listed_with_the_installed_version_after_an_upgrade() {
        use bcode_harness_models::{HarnessAuthBinding, HarnessAuthCustody, HarnessInstance};
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        let path = |name: &str| directory.path().join(name).to_str().unwrap().to_owned();
        let executable = path("native");
        std::fs::write(
            &executable,
            "#!/bin/sh\n[ \"$1\" = --version ] && echo 1.9.0 || printf 'model\\tModel\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let home = path("home");
        std::fs::create_dir(&home).unwrap();
        let instance = HarnessInstance {
            instance_id: "antigravity".into(),
            plugin_id: crate::PLUGIN_ID.into(),
            executable: executable.clone(),
            config_namespace: home.clone(),
            auth: HarnessAuthBinding {
                provider_id: crate::AUTH_PROVIDER_ID.into(),
                profile: "native".into(),
                credential_namespace: home.clone(),
                custody: HarnessAuthCustody::NativeManaged,
            },
        };
        let context = NativeServiceContext {
            plugin_id: crate::PLUGIN_ID.into(),
            request: bcode_plugin_sdk::ServiceRequest {
                interface_id: String::new(),
                operation: String::new(),
                payload: Vec::new(),
            },
            config: bcode_plugin_sdk::PluginConfigContext {
                config: serde_json::json!({"instances": {"antigravity": {
                    "executable": executable, "gemini_dir": home, "exact_version": "1.5.15"
                }}}),
                ..Default::default()
            },
            events: bcode_plugin_sdk::ServiceEventEmitter::default(),
            cancellation: bcode_plugin_sdk::ServiceCancellation::default(),
            bridge: bcode_plugin_sdk::ServiceBridge::default(),
            host: bcode_plugin_sdk::InvocationHostPort::default(),
            transient_progress_limits: bcode_plugin_sdk::TransientProgressLimits::default(),
        };
        let request = HarnessModelsRequest {
            schema_version: HARNESS_SCHEMA_VERSION,
            request_id: "models".into(),
            instance,
            kind: HarnessModelsRequestKind::DiscoverModels { also: None },
        };
        let response = AntigravityHarness::default()
            .serve_models(&request, &context)
            .unwrap();
        let HarnessModelsResponseKind::Models {
            native_version,
            models,
        } = response.kind
        else {
            panic!("expected Models, got {:?}", response.kind);
        };
        assert_eq!(native_version, "1.9.0");
        assert_eq!(models.len(), 1);
    }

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
