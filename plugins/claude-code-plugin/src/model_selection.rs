//! Optional model discovery/selection service; no model-provider or native agent loop.
use super::{
    ClaudeSession, HarnessFailure, HarnessServiceResponseKind, HarnessSessionTarget,
    InstanceConfig, InvocationCredential, PluginState,
};
use bcode_harness_models::{
    HarnessModel, HarnessModelEvidence, HarnessModelSelection, HarnessModelsRequest,
    HarnessModelsRequestKind, HarnessModelsResponseKind,
};

pub struct RetainedSelection {
    pub selection: HarnessModelSelection,
    pub evidence: Option<HarnessModelEvidence>,
}

pub fn same_selection(
    retained: Option<&RetainedSelection>,
    proposed: Option<&HarnessModelSelection>,
) -> bool {
    match (retained, proposed) {
        (None, None) => true,
        (Some(retained), Some(proposed)) => retained.selection == *proposed,
        _ => false,
    }
}

impl PluginState {
    pub(super) async fn invoke_models(
        &mut self,
        request: &HarnessModelsRequest,
        selected: &InstanceConfig,
        credential: &InvocationCredential,
    ) -> Result<HarnessModelsResponseKind, HarnessFailure> {
        match &request.kind {
            HarnessModelsRequestKind::DiscoverModels { also } => {
                // The configured instance owns executable, namespace and auth custody.
                // No prompt, resume, native conversation adoption or default provider is used.
                let options = selected.options_with_context(
                    &request.instance,
                    selected.config_directory.clone(),
                    None,
                    credential,
                )?;
                let session = ClaudeSession::spawn(options)
                    .await
                    .map_err(|_| HarnessFailure::Unavailable)?;
                let client = session.client();
                let result = async {
                    let initialize = client
                        .initialize()
                        .await
                        .map_err(|_| HarnessFailure::Unavailable)?;
                    let mut models = bcode_claude_code::available_models(&initialize)
                        .map_err(|_| HarnessFailure::Unsupported)?;
                    if let Some(also) = also
                        && models.len() < bcode_harness_models::MAX_HARNESS_MODELS
                        && !models.iter().any(|model| model.value == *also)
                        && client
                            .takes_unlisted_model(also)
                            .await
                            .map_err(|_| HarnessFailure::Unavailable)?
                    {
                        models.push(bcode_claude_code::NativeModel {
                            value: also.clone(),
                            display_name: also.clone(),
                            description: None,
                        });
                    }
                    Ok(HarnessModelsResponseKind::Models {
                        // The probed executable version that advertised this snapshot.
                        native_version: client.native_version().to_owned(),
                        models: models
                            .into_iter()
                            .map(|model| HarnessModel {
                                model_id: model.value,
                                display_name: model.display_name,
                                description: model.description,
                            })
                            .collect(),
                    })
                }
                .await;
                client.terminate();
                client
                    .wait_reaped()
                    .await
                    .map_err(|_| HarnessFailure::Uncertain)?;
                result
            }
            HarnessModelsRequestKind::OpenSelected { open, selection } => {
                // Resume model mutation is not a supported recovery path in this extension.
                if open.resume.is_some() {
                    return Err(HarnessFailure::Unsupported);
                }
                let opened = self
                    .open_with_model(
                        &request.instance,
                        open,
                        selected,
                        credential,
                        Some(selection),
                    )
                    .await?;
                let target = match opened {
                    HarnessServiceResponseKind::Prepared { response: value } => {
                        HarnessSessionTarget::Prepared { session: value }
                    }
                    HarnessServiceResponseKind::Opened { response: value } => {
                        HarnessSessionTarget::Confirmed { session: value }
                    }
                    _ => return Err(HarnessFailure::Uncertain),
                };
                let evidence = self
                    .model_selections
                    .get(&open.session_id)
                    .and_then(|retained| retained.evidence.clone())
                    .ok_or(HarnessFailure::Uncertain)?;
                Ok(HarnessModelsResponseKind::Selected { target, evidence })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_selection_cannot_be_replaced_by_legacy_or_another_model() {
        let selection = HarnessModelSelection {
            model_id: "exact-native-key".into(),
        };
        let retained = RetainedSelection {
            selection: selection.clone(),
            evidence: None,
        };
        assert!(same_selection(None, None));
        assert!(same_selection(Some(&retained), Some(&selection)));
        assert!(!same_selection(Some(&retained), None));
        assert!(!same_selection(None, Some(&selection)));
        assert!(!same_selection(
            Some(&retained),
            Some(&HarnessModelSelection {
                model_id: "different".into()
            })
        ));
    }
}
