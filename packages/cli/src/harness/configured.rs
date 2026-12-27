//! Configured-instance CLI adapter. Discovery is plugin-owned; all effects use managed Start.
use crate::CliError;
use bcode_client::ManagedSessionClient;
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessConfigurationFailure, HarnessInstance, HarnessInstanceCatalog,
    HarnessInstanceSelection as Selection, HarnessOpenRequest, HarnessPreparedInstance,
    HarnessRequest, HarnessRequestKind,
};
use bcode_plugin_sdk::managed_session::{
    self as managed, CallOperation, ManagedSessionCall, contract::client as endpoint,
};
use bcode_session_models::SessionId;
use clap::Args;
use std::path::PathBuf;

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Explicit configured selection and retained open identity; no native launch or auth arguments.
#[derive(Debug, Args)]
pub struct OpenOptions {
    /// Exact configured instance reference; never falls back to the default.
    #[arg(
        long,
        required_unless_present = "default_instance",
        conflicts_with = "default_instance"
    )]
    instance: Option<String>,
    /// Explicitly select the configured default, failing if none is configured.
    #[arg(long, conflicts_with = "instance")]
    default_instance: bool,
    /// Existing working directory; defaults to this process's current directory.
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Ordinary parent association only; grants no assistance or control authority.
    #[arg(long)]
    parent: Option<SessionId>,
    /// Retained Bcode session identity; generated when omitted. Reuse after lost acknowledgement.
    #[arg(long, requires = "open_id")]
    session_id: Option<SessionId>,
    /// Retained open mutation identity; generated when omitted. Reuse only with identical intent.
    #[arg(long, requires = "session_id")]
    open_id: Option<String>,
}

fn invalid(message: &str) -> CliError {
    CliError::InvalidArguments(message.into())
}

impl OpenOptions {
    fn selection(&self) -> Result<Selection, CliError> {
        match (&self.instance, self.default_instance) {
            (Some(instance_id), false) if !instance_id.trim().is_empty() => {
                Ok(Selection::Instance {
                    instance_id: instance_id.clone(),
                })
            }
            (None, true) => Ok(Selection::Default),
            _ => Err(invalid(
                "choose exactly one of --instance or --default-instance",
            )),
        }
    }

    fn build_call(&self, instance: HarnessInstance) -> Result<ManagedSessionCall, CliError> {
        let session_id = self.session_id.unwrap_or_default();
        if self.parent == Some(session_id) {
            return Err(invalid("managed session cannot be its own parent"));
        }
        let cwd = match &self.cwd {
            Some(path) => path.clone(),
            None => std::env::current_dir()
                .map_err(|_| invalid("current working directory is unavailable"))?,
        };
        let cwd = std::fs::canonicalize(cwd)
            .map_err(|_| invalid("managed working directory is unavailable"))?;
        if !cwd.is_dir() {
            return Err(invalid(
                "managed working directory must be an existing directory",
            ));
        }
        let working_directory = cwd
            .to_str()
            .ok_or_else(|| invalid("managed working directory must be valid UTF-8"))?
            .to_owned();
        let open_id = self
            .open_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let call = ManagedSessionCall {
            session_id: Some(session_id.into()),
            harness: HarnessRequest {
                schema_version: HARNESS_SCHEMA_VERSION,
                request_id: open_id.clone(),
                instance,
                kind: HarnessRequestKind::Open {
                    request: HarnessOpenRequest {
                        context: None,
                        open_id,
                        session_id: session_id.to_string(),
                        generation: 1,
                        working_directory,
                        resume: None,
                        parent_assistance: None,
                        bridged_tools: Vec::new(),
                    },
                },
            },
            parent_session_id: self.parent.map(|id| id.to_string()),
            assistance_destination_session_id: None,
        };
        // Validate through the same contract rules used by Start --request.
        call.validate(CallOperation::Start)
            .map_err(|_| invalid("invalid managed open request"))?;
        Ok(call)
    }
}

/// The checked `start` request frame carrying `call`.
fn start_frame(call: &ManagedSessionCall) -> Result<Vec<u8>, CliError> {
    CallOperation::Start
        .request_frame(call)
        .map_err(|_| invalid("invalid managed open envelope"))
}

/// Why the plugin refused `selection`, or the whole catalog when `None`. The plugin's refusal is a
/// fixed category, so the message carries nothing of the configuration's content.
fn unavailable(selection: Option<&Selection>, failure: HarnessConfigurationFailure) -> CliError {
    let subject = match selection {
        Some(Selection::Instance { instance_id }) => {
            format!("managed instance {instance_id:?} is unavailable")
        }
        Some(Selection::Default) => "the default managed instance is unavailable".to_owned(),
        None => "configured managed instances are unavailable".to_owned(),
    };
    let reason = match (failure, selection) {
        (HarnessConfigurationFailure::Disabled, _) => {
            "external agents are disabled or not configured in [plugins.config.\"bcode.harness\"]"
        }
        (HarnessConfigurationFailure::InvalidConfiguration, _) => {
            "the settings in [plugins.config.\"bcode.harness\"] are invalid"
        }
        (HarnessConfigurationFailure::InstanceUnavailable, Some(Selection::Default)) => {
            "no default_instance is configured"
        }
        (HarnessConfigurationFailure::InstanceUnavailable, _) => {
            "it is not configured or not enabled; `bcode harness list` shows the enabled instances"
        }
        (HarnessConfigurationFailure::InvalidRequest, _) => "the request is invalid",
        (HarnessConfigurationFailure::InstanceConflict, _) => {
            "it conflicts with an instance that is already configured"
        }
        (HarnessConfigurationFailure::CandidateUnavailable, _) => {
            "its native agent is not available"
        }
    };
    CliError::InvalidArguments(format!("{subject}: {reason}"))
}

pub(super) async fn list() -> Result<(), CliError> {
    let catalog: HarnessInstanceCatalog = ManagedSessionClient::default_endpoint()
        .configured_instances()
        .await?
        .map_err(|failure| unavailable(None, failure))?;
    for (reference, instance) in &catalog.instances {
        if reference != &instance.instance_id || instance.validate().is_err() {
            return Err(invalid("invalid managed instance catalog"));
        }
    }
    if catalog
        .default_instance
        .as_ref()
        .is_some_and(|id| !catalog.instances.contains_key(id))
    {
        return Err(invalid("invalid managed instance default"));
    }
    println!("{}", serde_json::to_string_pretty(&catalog)?);
    Ok(())
}

fn verify_prepared(
    selection: &Selection,
    prepared: &HarnessPreparedInstance,
) -> Result<(), CliError> {
    if &prepared.selection != selection || prepared.instance.validate().is_err() {
        return Err(invalid("managed instance preparation mismatch"));
    }
    if let Selection::Instance { instance_id } = selection
        && instance_id != &prepared.instance.instance_id
    {
        return Err(invalid("managed instance reference mismatch"));
    }
    Ok(())
}

pub(super) async fn open(options: OpenOptions) -> Result<(), CliError> {
    let selection = options.selection()?;
    let client = ManagedSessionClient::default_endpoint();
    let prepared = client
        .prepare_configured_instance(selection.clone())
        .await?
        .map_err(|failure| unavailable(Some(&selection), failure))?;
    verify_prepared(&selection, &prepared)?;
    let call = options.build_call(prepared.instance)?;
    let frame = start_frame(&call)?;
    // Publish exact retry input before any native mutation. If acknowledgement is lost, retain
    // this object for Start --request/reconciliation; never generate another session implicitly.
    eprintln!("Retain this exact managed Start request before retrying an uncertain open:");
    eprintln!("{}", serde_json::to_string(&call)?);
    let response = client
        .call_plugin_service(
            managed::INTERFACE_ID_STR.into(),
            CallOperation::Start.as_str().into(),
            frame,
        )
        .await?;
    if response.error.is_some() || response.payload.len() > MAX_RESPONSE_BYTES {
        return Err(invalid(
            "managed open outcome unavailable; retain the emitted request and reconcile before retrying",
        ));
    }
    let evidence = managed::decode_response_frame::<endpoint::StartEndpoint>(&response.payload)
        .map_err(|_| invalid("invalid managed open response; retain request and reconcile"))?;
    // Preserve the entire response, including prepared/confirmed distinctions and failures.
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({"request": call, "response": evidence}))?
    );
    Ok(())
}

#[cfg(test)]
mod tests;
