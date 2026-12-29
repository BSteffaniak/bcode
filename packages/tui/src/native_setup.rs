//! Reviewed first-run setup: native installations and other agents' credentials side by
//! side. Native protocols and credential formats stay plugin-owned.

use crate::TuiError as CliError;
use bcode_config::BcodeConfig;
use bcode_harness_models::{
    HarnessCandidateReadiness, HarnessInstallationCandidate, HarnessPrepareCandidateRequest,
    HarnessPrepareCandidateResponse, HarnessPrepareCandidateResponseKind,
};
use bcode_harness_models::{HarnessInstanceSelection, HarnessNativeSetup as NativeSetup};
use std::collections::BTreeSet;

/// Result of one setup journey.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeSetupOutcome {
    /// Nothing for the caller to act on. A native installation may still have been saved if
    /// the user closed the screen offered right after saving it.
    Unchanged,
    /// Configuration may have changed; re-read execution choices.
    Refresh,
    /// The provider setup is complete and the user asked for the first conversation.
    Launch(crate::SetupResult),
    /// The user approved another agent's credentials; the caller chooses a model for them.
    ExternalApproved(bcode_provider_auth_models::external::ExternalAuthCandidate),
}

/// Present credentials of other coding agents; discovery problems never block setup.
async fn external_candidates() -> Vec<bcode_provider_auth_models::external::ExternalAuthCandidate> {
    use bcode_provider_auth_models::external::ExternalAuthApplication as _;
    bcode_client::BcodeClient::default_endpoint()
        .discover_external_auth()
        .await
        .map_or_default(|candidates| {
            candidates
                .into_iter()
                .filter(|candidate| candidate.available)
                .collect()
        })
}

/// Confirm and persist approval for one discovered connection.
pub async fn approve_external(
    shell: &mut crate::TerminalShell,
    candidate: &bcode_provider_auth_models::external::ExternalAuthCandidate,
) -> Result<bool, CliError> {
    use bcode_provider_auth_models::external::ExternalAuthApplication as _;
    let outcome = crate::run_execution_confirmation_in_shell(shell, crate::QuickOnboardingInput {
        choices: vec![crate::QuickConnectionChoice {
            label: format!("Allow Bcode to use {} credentials", candidate.application),
            detail: format!(
                "Every local Bcode application may use them for {}. Requests use that account's quota or billing. Disconnecting later (`bcode auth disconnect`) does not sign you out of {}.",
                candidate.target.provider_id, candidate.application
            ),
        }],
        recovery: Some("Nothing is approved until you confirm. Close to leave everything unchanged.".into()),
    })
    .await?;
    if !matches!(outcome, crate::QuickOnboardingOutcome::Selected(0)) {
        return Ok(false);
    }
    shell.announce("Connecting…")?;
    bcode_client::BcodeClient::default_endpoint()
        .approve_external_auth(candidate.clone())
        .await
        .map_err(|error| {
            CliError::Io(std::io::Error::other(format!(
                "External connection failed: {error}."
            )))
        })?;
    Ok(true)
}

/// Setup refusal naming the failed step; reasons are fixed text, never native output.
fn unavailable(reason: &'static str) -> CliError {
    CliError::Io(std::io::Error::other(format!(
        "Native setup changed or is unavailable ({reason}); no fallback or configuration change was selected"
    )))
}

/// Discover native-owned installation/account observations, not provider credentials.
/// Also returns the plugins that could not look everywhere.
async fn candidates() -> Result<(Vec<HarnessInstallationCandidate>, BTreeSet<String>), CliError> {
    let observed = bcode_client::ManagedSessionClient::default_endpoint()
        .discover_candidates(
            bcode_plugin_sdk::managed_session::ManagedCandidatesRequest {
                request_id: uuid::Uuid::new_v4().to_string(),
            },
        )
        .await?;
    let mut candidates = Vec::new();
    let mut incomplete = BTreeSet::new();
    for plugin in observed.plugins {
        match plugin.kind {
            bcode_harness_models::HarnessCandidatesResponseKind::Candidates {
                candidates: found,
                complete: covered,
            } => {
                candidates.extend(found);
                if !covered {
                    incomplete.insert(plugin.plugin_id);
                }
            }
            bcode_harness_models::HarnessCandidatesResponseKind::Failure { .. } => {
                incomplete.insert(plugin.plugin_id);
            }
        }
    }
    Ok((candidates, incomplete))
}

/// One explicit setup journey; closing never falls through to a provider connection. Only with
/// the options of a `launch` can the outcome be one.
pub async fn run(
    shell: &mut crate::TerminalShell,
    no_discovery: bool,
    launch: Option<crate::TuiLaunchOptions>,
) -> Result<NativeSetupOutcome, CliError> {
    if no_discovery {
        return provider_setup(shell, no_discovery, launch, NativeSetupOutcome::Unchanged).await;
    }
    Box::pin(run_until_chosen(shell, true, launch)).await
}

/// The tools and credentials alone, for a caller that is the provider setup itself.
pub async fn run_tools(shell: &mut crate::TerminalShell) -> Result<NativeSetupOutcome, CliError> {
    Box::pin(run_until_chosen(shell, false, None)).await
}

/// Offer the choices again after a failure, whose reason the user has read.
async fn run_until_chosen(
    shell: &mut crate::TerminalShell,
    offer_providers: bool,
    launch: Option<crate::TuiLaunchOptions>,
) -> Result<NativeSetupOutcome, CliError> {
    loop {
        let error = match Box::pin(choose(shell, offer_providers, launch)).await {
            Err(error) if shell.can_continue() => error,
            result => return result,
        };
        let action = shell
            .show_error(&format!(
                "This did not succeed.\n\n{}\n\nRetry and back both return to the choices.",
                crate::failure_reason(&error)
            ))
            .await?;
        if action == crate::TerminalRecoveryAction::Close {
            return Ok(NativeSetupOutcome::Unchanged);
        }
    }
}

/// Set up a provider; `closed` is the outcome when the user leaves without a start.
async fn provider_setup(
    shell: &mut crate::TerminalShell,
    no_discovery: bool,
    launch: Option<crate::TuiLaunchOptions>,
    closed: NativeSetupOutcome,
) -> Result<NativeSetupOutcome, CliError> {
    let result = shell.run_setup(!no_discovery, launch).await?;
    Ok(
        if result.continuation == bcode_settings::SetupContinuation::Launch {
            NativeSetupOutcome::Launch(result)
        } else {
            closed
        },
    )
}

/// What the choices are about, and what could not be looked at.
fn introduction(incomplete: &BTreeSet<String>, failure: Option<&CliError>) -> String {
    let found = match failure {
        Some(error) => format!(
            "The installed coding agents could not be inspected: {}.",
            crate::failure_reason(error)
        ),
        None if incomplete.is_empty() => "Found these coding agents on this machine.".to_owned(),
        None => "Found these coding agents; some locations could not be checked.".to_owned(),
    };
    format!(
        "{found} Each tool keeps its own sign-in; nothing is installed. The one that you choose is remembered."
    )
}

async fn choose(
    shell: &mut crate::TerminalShell,
    offer_providers: bool,
    launch: Option<crate::TuiLaunchOptions>,
) -> Result<NativeSetupOutcome, CliError> {
    let inspected = Box::pin(shell.wait("Inspecting native installations", async {
        Ok(candidates().await)
    }))
    .await?;
    let (observed, incomplete, failure) = match inspected {
        None => return Ok(NativeSetupOutcome::Refresh),
        Some(Ok((observed, incomplete))) => (observed, incomplete, None),
        // Providers do not need the tools, so that they stay on offer.
        Some(Err(error)) => (Vec::new(), BTreeSet::new(), Some(error)),
    };
    let external = external_candidates().await;
    if observed.is_empty() && external.is_empty() && failure.is_none() {
        if offer_providers {
            return provider_setup(shell, false, launch, NativeSetupOutcome::Unchanged).await;
        }
        shell
            .show_error_without_retry(
                "No other coding agent was found on this machine. Go back and connect a provider account.",
            )
            .await?;
        return Ok(NativeSetupOutcome::Unchanged);
    }
    let entries = ordered_entries(
        &observed
            .iter()
            .map(|candidate| (tool_label(candidate), candidate.readiness))
            .collect::<Vec<_>>(),
        &external
            .iter()
            .map(|candidate| agent_name(&candidate.application).to_owned())
            .collect::<Vec<_>>(),
    );
    let mut choices = agent_choices(&entries, &observed, &external);
    let provider_index = choices.len();
    let introduction = introduction(&incomplete, failure.as_ref());
    let outcome = if offer_providers {
        choices.push(crate::QuickConnectionChoice {
            label: "Provider connections and advanced settings".into(),
            detail: "Optional alternative; native execution and existing agent credentials do not require a provider API key".into(),
        });
        crate::run_backend_selection_in_shell(
            shell,
            crate::QuickOnboardingInput {
                choices,
                recovery: Some(introduction),
            },
        )
        .await?
    } else {
        crate::quick_onboarding::run_choice_in_shell(
            shell,
            "Coding agents",
            crate::QuickOnboardingInput {
                choices,
                recovery: Some(introduction),
            },
        )
        .await?
        .map_or(
            crate::QuickOnboardingOutcome::Close,
            crate::QuickOnboardingOutcome::Selected,
        )
    };
    match outcome {
        crate::QuickOnboardingOutcome::Selected(index) if index < provider_index => {
            match entries[index] {
                SetupEntry::Native(native) => {
                    let refresh = Box::pin(configure(shell, observed[native].clone())).await?;
                    Ok(if refresh {
                        NativeSetupOutcome::Refresh
                    } else {
                        NativeSetupOutcome::Unchanged
                    })
                }
                SetupEntry::External(external_index) => {
                    let candidate = &external[external_index];
                    Ok(if Box::pin(approve_external(shell, candidate)).await? {
                        NativeSetupOutcome::ExternalApproved(candidate.clone())
                    } else {
                        NativeSetupOutcome::Unchanged
                    })
                }
            }
        }
        crate::QuickOnboardingOutcome::Selected(_) | crate::QuickOnboardingOutcome::Advanced => {
            provider_setup(shell, false, launch, NativeSetupOutcome::Refresh).await
        }
        _ => Ok(NativeSetupOutcome::Unchanged),
    }
}

/// The installed agents and the credentials of other agents, as entries of the picker.
fn agent_choices(
    entries: &[SetupEntry],
    observed: &[HarnessInstallationCandidate],
    external: &[bcode_provider_auth_models::external::ExternalAuthCandidate],
) -> Vec<crate::QuickConnectionChoice> {
    let catalog = bcode_model_catalog::ModelCatalog::load_bundled().ok();
    let provider_name = |id: &str| {
        catalog
            .as_ref()
            .and_then(|catalog| catalog.provider(id))
            .map_or_else(|| id.to_owned(), |provider| provider.display_name.clone())
    };
    entries
        .iter()
        .map(|entry| match *entry {
            SetupEntry::Native(index) => {
                let candidate = &observed[index];
                crate::QuickConnectionChoice {
                    label: format!("Run {}", tool_label(candidate)),
                    detail: format!(
                        "{} · {} · {} · {}",
                        candidate.native_version,
                        readiness_label(candidate),
                        home_relative(candidate.executable.invocation()),
                        home_relative(&candidate.config_namespace)
                    ),
                }
            }
            SetupEntry::External(index) => {
                let candidate = &external[index];
                crate::QuickConnectionChoice {
                    label: format!(
                        "Use {} credentials for {} in Bcode",
                        candidate.application,
                        provider_name(&candidate.target.provider_id)
                    ),
                    detail: format!(
                        "{} ({}) · read in place when Bcode makes requests; never copied, refreshed, or modified",
                        candidate.target.provider_id, candidate.target.method_id
                    ),
                }
            }
        })
        .collect()
}

/// One Setup picker entry, by index into its source list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetupEntry {
    Native(usize),
    External(usize),
}

/// Agent a credential source belongs to: `Codex (ChatGPT sign-in)` belongs to `Codex`.
fn agent_name(application: &str) -> &str {
    application
        .split_once(" (")
        .map_or(application, |(agent, _)| agent)
}

fn tool_label(candidate: &HarnessInstallationCandidate) -> String {
    bcode_session_view::external_projection::harness_display_label(&candidate.plugin_id)
}

/// Put what is signed in first and what cannot be used yet last. Within that, group entries by agent
/// with its native installation before its credentials, and otherwise keep the discovery order.
fn ordered_entries(
    native_agents: &[(String, HarnessCandidateReadiness)],
    external_agents: &[String],
) -> Vec<SetupEntry> {
    let entries: Vec<(&str, SetupEntry)> = native_agents
        .iter()
        .enumerate()
        .map(|(index, (agent, _))| (agent.as_str(), SetupEntry::Native(index)))
        .chain(
            external_agents
                .iter()
                .enumerate()
                .map(|(index, agent)| (agent.as_str(), SetupEntry::External(index))),
        )
        .collect();
    let mut agents: Vec<&str> = Vec::new();
    for (agent, _) in &entries {
        if !agents.contains(agent) {
            agents.push(agent);
        }
    }
    let mut ordered: Vec<SetupEntry> = agents
        .iter()
        .flat_map(|agent| {
            entries
                .iter()
                .filter(move |(other, _)| other == agent)
                .map(|(_, entry)| *entry)
        })
        .collect();
    ordered.sort_by_key(|entry| match entry {
        SetupEntry::Native(index) => match native_agents[*index].1 {
            HarnessCandidateReadiness::ExistingNativeLogin => 0,
            HarnessCandidateReadiness::Unknown => 1,
            HarnessCandidateReadiness::LoginRequired => 2,
            HarnessCandidateReadiness::Unsupported => 3,
        },
        // That the file is there does not tell whether it holds a credential for this provider.
        SetupEntry::External(_) => 1,
    });
    ordered
}

/// A path for display, abbreviating the user's home directory as `~`.
fn home_relative(path: &str) -> String {
    std::env::var("HOME")
        .ok()
        .filter(|home| !home.is_empty() && home != "/")
        .and_then(|home| {
            path.strip_prefix(&home)
                .filter(|rest| rest.is_empty() || rest.starts_with('/'))
                .map(|rest| format!("~{rest}"))
        })
        .unwrap_or_else(|| path.to_owned())
}

fn readiness_label(candidate: &HarnessInstallationCandidate) -> String {
    match (candidate.readiness, &candidate.sign_in) {
        (HarnessCandidateReadiness::ExistingNativeLogin, Some(sign_in)) => {
            format!("signed in with {sign_in}")
        }
        (HarnessCandidateReadiness::ExistingNativeLogin, None) => "signed in".into(),
        (HarnessCandidateReadiness::LoginRequired, _) => "sign-in required".into(),
        (HarnessCandidateReadiness::Unsupported, _) => "unsupported version".into(),
        (HarnessCandidateReadiness::Unknown, _) => "sign-in status unknown".into(),
    }
}

async fn prepare(
    config: &BcodeConfig,
    request: &HarnessPrepareCandidateRequest,
) -> Result<(NativeSetup, HarnessPrepareCandidateResponse), CliError> {
    let client = bcode_client::ManagedSessionClient::default_endpoint();
    let response = client.prepare_candidate(request.clone()).await?;
    let HarnessPrepareCandidateResponseKind::Prepared { response: native } = &response.kind else {
        return Err(unavailable("installation preparation rejected"));
    };
    let adapter = config
        .plugins
        .config
        .get(&native.instance.plugin_id)
        .map(serde_json::to_value)
        .transpose()
        .map_err(|_| unavailable("adapter settings unreadable"))?
        .unwrap_or_else(|| serde_json::json!({}));
    let prepared = client
        .prepare_native_setup(bcode_harness_models::HarnessNativeSetupRequest {
            request: request.clone(),
            response: response.clone(),
            adapter_configuration: adapter,
            make_default: false,
        })
        .await?
        .map_err(|_| unavailable("instance settings refused"))?;
    verify(&prepared, request, &response)?;
    Ok((prepared, response))
}

fn verify(
    prepared: &NativeSetup,
    request: &HarnessPrepareCandidateRequest,
    response: &HarnessPrepareCandidateResponse,
) -> Result<(), CliError> {
    response
        .validate_for(request, &request.candidate.plugin_id)
        .map_err(|_| unavailable("preparation mismatch"))?;
    if !matches!(&response.kind, HarnessPrepareCandidateResponseKind::Prepared { response: native } if native.as_ref() == &prepared.native)
        || prepared.harness.prepared.instance != prepared.native.instance
        || prepared.harness.prepared.selection
            != (HarnessInstanceSelection::Instance {
                instance_id: request.instance_id.clone(),
            })
    {
        return Err(unavailable("preparation mismatch"));
    }
    if prepared.harness.configuration["enabled"] != true
        || prepared.harness.configuration["instances"][&request.instance_id]["enabled"] != true
        || prepared.harness.configuration["instances"][&request.instance_id]["instance"]
            != serde_json::to_value(&prepared.native.instance)
                .map_err(|_| unavailable("instance encoding"))?
        || prepared.adapter_configuration["instances"][&request.instance_id]
            != prepared.native.adapter_settings
    {
        return Err(unavailable("instance settings mismatch"));
    }
    Ok(())
}

/// A readable instance identity derived from the plugin (`bcode.claude-code` becomes
/// `claude-code`), suffixed only when that name is already configured.
fn friendly_instance_id(config: &BcodeConfig, plugin_id: &str) -> String {
    let base: String = plugin_id
        .rsplit(['.', '/', ':'])
        .next()
        .unwrap_or_default()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let base = if base.trim_matches('-').is_empty() {
        "native".to_owned()
    } else {
        base.trim_matches('-').to_owned()
    };
    let taken = |id: &str| {
        [plugin_id, "bcode.harness"].iter().any(|owner| {
            config
                .plugins
                .config
                .get(*owner)
                .and_then(|settings| settings.get("instances"))
                .and_then(toml::Value::as_table)
                .is_some_and(|instances| instances.contains_key(id))
        })
    };
    if !taken(&base) {
        return base;
    }
    // Configured instances are bounded, so a free suffix exists well within this range.
    (2_u32..=1024)
        .map(|suffix| format!("{base}-{suffix}"))
        .find(|candidate| !taken(candidate))
        .unwrap_or_else(|| format!("{base}-{}", uuid::Uuid::new_v4()))
}

/// The instance already configured for an installation.
struct ExistingInstance {
    instance: bcode_harness_models::HarnessInstance,
    /// Setup saved it, and no configuration file declares it.
    saved_by_setup: bool,
}

/// Effective native catalog as configuration, with the instance already configured for this
/// exact installation, if any.
async fn native_catalog_config(
    candidate: &HarnessInstallationCandidate,
) -> Result<(BcodeConfig, Option<ExistingInstance>), CliError> {
    let mut config = bcode_config::load_config()?;
    let client = bcode_client::ManagedSessionClient::default_endpoint();
    let resolution = client.native_registration_resolution().await?;
    // Use the effective identity catalog for reuse and collision-free local IDs.
    if resolution
        .configurations
        .get("bcode.harness")
        .and_then(|value| value.get("enabled"))
        == Some(&serde_json::json!(false))
    {
        return Err(unavailable(
            "native registrations are disabled by configuration",
        ));
    }
    let Some(generic) = resolution.configurations.get("bcode.harness") else {
        return Ok((config, None));
    };
    if let Some(entries) = generic
        .get("instances")
        .and_then(serde_json::Value::as_object)
    {
        for (id, entry) in entries {
            if entry.get("enabled") == Some(&serde_json::json!(false)) {
                continue;
            }
            if let Some(value) = entry.get("instance") {
                let instance: bcode_harness_models::HarnessInstance =
                    serde_json::from_value(value.clone())?;
                if instance.plugin_id == candidate.plugin_id
                    && instance.executable == candidate.executable.invocation()
                    && instance.config_namespace == candidate.config_namespace
                {
                    let saved_by_setup =
                        resolution.origins.get(id).map(String::as_str) == Some("local");
                    return Ok((
                        config,
                        Some(ExistingInstance {
                            instance,
                            saved_by_setup,
                        }),
                    ));
                }
            }
        }
    }
    config.plugins.config.insert(
        "bcode.harness".into(),
        toml::Value::try_from(generic).map_err(|_| unavailable("invalid native catalog"))?,
    );
    Ok((config, None))
}

/// Whether `name` means the harness of `plugin_id`: its whole identity, or the readable end of it
/// (`claude-code` for `bcode.claude-code`), also without saying that it is a harness (`codex` for
/// `bcode.codex-harness`).
fn names_harness(name: &str, plugin_id: &str) -> bool {
    let end = plugin_id
        .rsplit(['.', '/', ':'])
        .next()
        .unwrap_or(plugin_id);
    !name.is_empty()
        && (name == plugin_id || name == end || end.strip_suffix("-harness") == Some(name))
}

/// The one of `found` that somebody means with `name`, or nothing when there is none.
fn only<T>(
    name: &str,
    mut found: Vec<T>,
    label: impl Fn(&T) -> String,
) -> Result<Option<T>, CliError> {
    if found.len() > 1 {
        let names = found.iter().map(label).collect::<Vec<_>>().join(", ");
        return Err(CliError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "\"{name}\" is more than one harness here: {names}. Name one that is set up in Bcode"
            ),
        )));
    }
    Ok(found.pop())
}

/// The harness that somebody named.
///
/// That is the instance set up in Bcode under that name, or the only one of that tool. A tool that
/// is installed on this computer and not set up in Bcode yet is set up now, as the terminal's setup
/// does it, because its name says that it is wanted.
///
/// # Errors
///
/// Returns an error when there is no such harness, when several could be meant, or when the one
/// that is installed cannot be used. These are I/O errors of the kinds `NotFound`, `InvalidInput`
/// and `Unsupported`. Any other kind means that this computer could not tell, for example because
/// the tool did not answer in time, and that asking again may help.
pub async fn harness_instance(
    name: &str,
) -> Result<bcode_harness_models::HarnessInstance, CliError> {
    let mut instances = crate::execution_flow::configured_instances().await?;
    if let Some(instance) = instances.remove(name) {
        return Ok(instance);
    }
    let of_the_tool = instances
        .into_values()
        .filter(|instance| names_harness(name, &instance.plugin_id))
        .collect();
    if let Some(instance) = only(name, of_the_tool, |instance| instance.instance_id.clone())? {
        return Ok(instance);
    }
    let (found, incomplete) = candidates().await?;
    let known = found
        .iter()
        .map(|candidate| candidate.plugin_id.clone())
        .collect::<BTreeSet<_>>();
    let mut installed = found
        .into_iter()
        .filter(|candidate| names_harness(name, &candidate.plugin_id))
        .collect::<Vec<_>>();
    // Of several installations of one tool, the first is the one that a shell runs.
    installed.dedup_by(|later, first| later.plugin_id == first.plugin_id);
    let Some(candidate) = only(name, installed, |candidate| candidate.plugin_id.clone())? else {
        let known = known.into_iter().collect::<Vec<_>>().join(", ");
        let known = if known.is_empty() {
            "none".to_owned()
        } else {
            known
        };
        // Whether another tool answered does not matter.
        let unsure = incomplete
            .iter()
            .any(|plugin_id| names_harness(name, plugin_id));
        return Err(CliError::Io(std::io::Error::new(
            if unsure {
                std::io::ErrorKind::TimedOut
            } else {
                std::io::ErrorKind::NotFound
            },
            format!("there is no harness \"{name}\" on this computer (installed: {known})"),
        )));
    };
    let unusable = match candidate.readiness {
        HarnessCandidateReadiness::LoginRequired => Some("is not signed in. Sign in to it first"),
        HarnessCandidateReadiness::Unsupported => {
            Some("has a version that Bcode does not work with")
        }
        HarnessCandidateReadiness::ExistingNativeLogin | HarnessCandidateReadiness::Unknown => None,
    };
    if let Some(reason) = unusable {
        return Err(CliError::Io(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!("the harness \"{name}\" {reason}"),
        )));
    }
    register(candidate).await
}

/// Set an installation up in Bcode without asking anybody.
async fn register(
    candidate: HarnessInstallationCandidate,
) -> Result<bcode_harness_models::HarnessInstance, CliError> {
    let client = bcode_client::ManagedSessionClient::default_endpoint();
    let snapshot = client.native_registration_snapshot().await?;
    let (config, existing) = native_catalog_config(&candidate).await?;
    if let Some(existing) = existing {
        return Ok(existing.instance);
    }
    let request = preparation(&config, candidate);
    let (prepared, _) = prepare(&config, &request).await?;
    commit(&client, request, snapshot.revision, &prepared).await?;
    Ok(prepared.native.instance)
}

/// The request that readies `candidate` under a readable name that is still free.
fn preparation(
    config: &BcodeConfig,
    candidate: HarnessInstallationCandidate,
) -> HarnessPrepareCandidateRequest {
    HarnessPrepareCandidateRequest {
        schema_version: bcode_harness_models::HARNESS_SCHEMA_VERSION,
        request_id: uuid::Uuid::new_v4().to_string(),
        instance_id: friendly_instance_id(config, &candidate.plugin_id),
        candidate,
    }
}

/// Whether the installation has another version than when Setup `saved` it.
///
/// Without a readable account status the new settings would lack what the saved ones attest, such as
/// that signing in works, so those stay.
fn is_upgraded(
    saved: &bcode_harness_models::Registration,
    candidate: &HarnessInstallationCandidate,
) -> bool {
    candidate.readiness != HarnessCandidateReadiness::Unknown
        && saved
            .adapter_settings
            .get("exact_version")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|version| version != candidate.native_version)
}

/// Save an upgraded installation again under its own name.
async fn refresh(
    client: &bcode_client::ManagedSessionClient,
    config: &BcodeConfig,
    candidate: HarnessInstallationCandidate,
    saved: &bcode_harness_models::Registration,
    revision: String,
) -> Result<(), CliError> {
    let request = HarnessPrepareCandidateRequest {
        instance_id: saved.instance.instance_id.clone(),
        ..preparation(config, candidate)
    };
    let (prepared, _) = prepare(config, &request).await?;
    if saved.instance != prepared.native.instance {
        return Err(unavailable("installation changed"));
    }
    commit(client, request, revision, &prepared).await
}

/// Have the daemon keep `prepared`, if nothing changed since `revision`.
async fn commit(
    client: &bcode_client::ManagedSessionClient,
    request: HarnessPrepareCandidateRequest,
    revision: String,
    prepared: &NativeSetup,
) -> Result<(), CliError> {
    client
        .commit_native_registration(
            bcode_plugin_sdk::managed_session::ManagedRegistrationCommitRequest {
                prepare: request,
                expected_revision: revision,
                expected_registration: bcode_harness_models::Registration {
                    instance: prepared.native.instance.clone(),
                    adapter_settings: prepared.native.adapter_settings.clone(),
                },
            },
        )
        .await?;
    Ok(())
}

async fn configure(
    shell: &mut crate::TerminalShell,
    candidate: HarnessInstallationCandidate,
) -> Result<bool, CliError> {
    let signed_in = candidate.readiness == HarnessCandidateReadiness::ExistingNativeLogin;
    // Preparing asks the tool itself, which takes a moment.
    shell.announce(&format!("Setting up {}…", tool_label(&candidate)))?;
    let client = bcode_client::ManagedSessionClient::default_endpoint();
    let snapshot = client.native_registration_snapshot().await?;
    let (config, existing) = native_catalog_config(&candidate).await?;
    if let Some(ExistingInstance {
        instance,
        saved_by_setup,
    }) = existing
    {
        // Declared settings are the user's to change.
        if saved_by_setup
            && let Some(saved) = snapshot.registrations.get(&instance.instance_id)
            && is_upgraded(saved, &candidate)
            && let Err(error) = refresh(&client, &config, candidate, saved, snapshot.revision).await
        {
            // The saved settings still work, also for signing in.
            tracing::warn!(%error, "could not save the new version of an installation");
        }
        if !signed_in {
            sign_in(shell, instance).await?;
        }
        return Ok(true);
    }
    let request = preparation(&config, candidate);
    // Choosing the tool was the decision; what is saved can be changed in Setup.
    let (prepared, _) = prepare(&config, &request).await?;
    commit(&client, request, snapshot.revision, &prepared).await?;
    let instance = prepared.native.instance;
    // Already signed in: go straight to choosing a model.
    if signed_in {
        return Ok(!shell.stop_requested());
    }
    let outcome = crate::run_backend_selection_in_shell(shell, crate::QuickOnboardingInput {
        choices: vec![
            crate::QuickConnectionChoice { label: "Sign in".into(), detail: "Run the tool's own sign-in in this terminal; your credentials never pass through Bcode".into() },
            crate::QuickConnectionChoice { label: "Choose a model".into(), detail: "Pick a model and start chatting".into() },
        ],
        recovery: Some("All set. Sign in to the tool first, then choose a model.".into()),
    }).await?;
    if matches!(outcome, crate::QuickOnboardingOutcome::Selected(0)) {
        sign_in(shell, instance).await?;
    }
    Ok(
        matches!(outcome, crate::QuickOnboardingOutcome::Selected(0 | 1))
            && !shell.stop_requested(),
    )
}

async fn sign_in(
    shell: &mut crate::TerminalShell,
    instance: bcode_harness_models::HarnessInstance,
) -> Result<(), CliError> {
    use bcode_plugin_sdk::managed_session::{self as managed, CallOperation, contract::client};
    let session_id = bcode_session_models::SessionId::new();
    let call = crate::execution_flow::managed_start_call(
        instance.clone(),
        session_id,
        uuid::Uuid::new_v4().to_string(),
        &std::env::current_dir()?,
    )?;
    let frame = CallOperation::Start
        .request_frame(&call)
        .map_err(|_| unavailable("request encoding"))?;
    let client = bcode_client::ManagedSessionClient::default_endpoint();
    let response = client
        .call_plugin_service(
            managed::INTERFACE_ID_STR.into(),
            CallOperation::Start.as_str().into(),
            frame,
        )
        .await?;
    if response.error.is_some() {
        return Err(unavailable("session start refused"));
    }
    let response = managed::decode_response_frame::<client::StartEndpoint>(&response.payload)
        .map_err(|_| unavailable("session start unreadable"))?;
    crate::execution_flow::managed_started_session(
        &response,
        session_id,
        &call.harness.request_id,
        &instance.instance_id,
    )?;
    let interface = client
        .session_terminal_auth_interface(session_id, &instance.instance_id)
        .await?
        .ok_or_else(|| unavailable("terminal login unavailable"))?;
    #[cfg(unix)]
    {
        let mut flow = bcode_client::ManagedSessionClient::default_endpoint()
            .session_auth_flow(session_id, &instance.instance_id)
            .await?;
        let (_, status) = shell.run_managed_auth_handoff(&mut flow, interface).await?;
        if status.readiness != bcode_provider_auth_models::managed::AuthReadiness::Ready {
            shell.show_error_without_retry("Native login is not ready. Inspect the visible setup session before explicitly trying login again; no automatic retry or provider fallback.").await?;
        }
    }
    #[cfg(not(unix))]
    {
        drop(interface);
        shell
            .show_error_without_retry(
                "Native terminal login is unsupported on this platform. No fallback was selected.",
            )
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn setup_entries_begin_with_what_is_signed_in_and_group_each_agent() {
        use HarnessCandidateReadiness::{ExistingNativeLogin, LoginRequired, Unknown};
        let native = [
            ("Antigravity".to_owned(), LoginRequired),
            ("Codex".to_owned(), Unknown),
            ("Claude Code".to_owned(), ExistingNativeLogin),
        ];
        let external = [
            "OpenCode".to_owned(),
            agent_name("Codex (ChatGPT sign-in)").to_owned(),
            agent_name("Codex (API key)").to_owned(),
        ];
        assert_eq!(
            ordered_entries(&native, &external),
            [
                SetupEntry::Native(2),
                SetupEntry::Native(1),
                SetupEntry::External(1),
                SetupEntry::External(2),
                SetupEntry::External(0),
                SetupEntry::Native(0),
            ]
        );
        assert_eq!(agent_name("Pi"), "Pi");
    }

    #[test]
    fn credentials_of_one_agent_for_several_providers_can_be_told_apart() {
        use bcode_provider_auth_models::external::{ExternalAuthCandidate, ExternalAuthTarget};
        let candidate = |provider: &str| ExternalAuthCandidate {
            binding_id: provider.to_owned(),
            target: ExternalAuthTarget {
                plugin_id: "example.provider".to_owned(),
                provider_id: provider.to_owned(),
                method_id: "api_key".to_owned(),
                source_id: "example".to_owned(),
            },
            application: "Example".to_owned(),
            available: true,
        };
        let labels: Vec<String> = agent_choices(
            &[SetupEntry::External(0), SetupEntry::External(1)],
            &[],
            &[candidate("openai"), candidate("not-in-the-catalog")],
        )
        .into_iter()
        .map(|choice| choice.label)
        .collect();
        assert_eq!(
            labels,
            [
                "Use Example credentials for OpenAI in Bcode",
                "Use Example credentials for not-in-the-catalog in Bcode",
            ]
        );
    }

    #[test]
    fn a_harness_is_named_by_its_tool_unless_that_could_mean_several() {
        assert!(names_harness("native", "example.native"));
        assert!(names_harness("example.native", "example.native"));
        assert!(!names_harness("example", "example.native"));
        assert!(!names_harness("", "example.native"));
        assert!(names_harness("codex", "bcode.codex-harness"));
        assert!(names_harness("codex-harness", "bcode.codex-harness"));
        assert!(!names_harness("harness", "bcode.codex-harness"));
        assert!(!names_harness("", "example.-harness"));

        let one_of = |found: &[&str]| {
            only("native", found.to_vec(), |name| (*name).to_owned())
                .map(|found| found.map(str::to_owned))
        };
        assert_eq!(one_of(&[]).unwrap(), None);
        assert_eq!(one_of(&["primary"]).unwrap().as_deref(), Some("primary"));
        let several = one_of(&["primary", "work"]).unwrap_err().to_string();
        assert!(several.contains("primary, work"), "{several}");
    }

    fn proposal() -> (
        HarnessPrepareCandidateRequest,
        HarnessPrepareCandidateResponse,
        NativeSetup,
    ) {
        let candidate = json!({
            "plugin_id":"example.native", "executable":{"canonical_path":"/opt/native",
                "byte_len":12,"modified_unix_nanos":null,"file_key":null},
            "native_version":"1.0.0","config_namespace":"/native/config",
            "custody":"native_managed","readiness":"login_required"
        });
        let request: HarnessPrepareCandidateRequest = serde_json::from_value(json!({
            "schema_version":bcode_harness_models::HARNESS_SCHEMA_VERSION,
            "request_id":"prepare","instance_id":"primary","candidate":candidate
        }))
        .unwrap();
        let instance = json!({"instance_id":"primary","plugin_id":"example.native",
            "executable":"/opt/native","config_namespace":"/native/config",
            "auth":{"provider_id":"example","profile":"native",
                "credential_namespace":"/native/config","custody":"native_managed"}});
        let native = json!({"candidate":candidate,"instance":instance,
            "adapter_settings":{"native_owned":true}});
        let response = serde_json::from_value(json!({
            "schema_version":bcode_harness_models::HARNESS_SCHEMA_VERSION,
            "request_id":"prepare","plugin_id":"example.native",
            "kind":{"kind":"prepared","response":native}
        }))
        .unwrap();
        let prepared = serde_json::from_value(json!({
            "native":native,
            "adapter_configuration":{"instances":{"primary":{"native_owned":true}}},
            "harness":{"prepared":{"selection":{"kind":"instance","instance_id":"primary"},
                "instance":instance},"configuration":{"enabled":true,
                "instances":{"primary":{"enabled":true,"instance":instance}}}}
        }))
        .unwrap();
        (request, response, prepared)
    }

    #[test]
    fn instance_ids_are_readable_and_never_reuse_a_configured_name() {
        let mut config = BcodeConfig::default();
        assert_eq!(
            friendly_instance_id(&config, "bcode.claude-code"),
            "claude-code"
        );
        config.plugins.config.insert(
            "bcode.harness".into(),
            toml::from_str("[instances.claude-code]\nenabled = true\n").unwrap(),
        );
        assert_eq!(
            friendly_instance_id(&config, "bcode.claude-code"),
            "claude-code-2"
        );
        assert_eq!(
            friendly_instance_id(&config, "bcode.codex-harness"),
            "codex-harness"
        );
    }

    #[test]
    fn only_another_version_with_a_known_account_status_is_saved_again() {
        let (request, _, prepared) = proposal();
        let mut candidate = request.candidate;
        let mut saved = bcode_harness_models::Registration {
            instance: prepared.native.instance,
            adapter_settings: json!({"exact_version": "1.0.0", "verified_native_auth": true}),
        };
        assert!(!is_upgraded(&saved, &candidate));
        candidate.native_version = "1.1.0".into();
        assert!(is_upgraded(&saved, &candidate));
        candidate.readiness = HarnessCandidateReadiness::Unknown;
        assert!(!is_upgraded(&saved, &candidate));
        candidate.readiness = HarnessCandidateReadiness::ExistingNativeLogin;
        assert!(is_upgraded(&saved, &candidate));
        saved.adapter_settings = json!({"native_owned": true});
        assert!(!is_upgraded(&saved, &candidate));
    }

    #[test]
    fn setup_commit_requires_exact_native_and_generic_instance_echoes() {
        let (request, response, prepared) = proposal();
        assert!(verify(&prepared, &request, &response).is_ok());
        for pointer in [
            "/harness/configuration/instances/primary/instance/executable",
            "/harness/configuration/instances/primary/instance/auth/credential_namespace",
            "/harness/configuration/instances/primary/instance/instance_id",
            "/harness/prepared/selection/instance_id",
        ] {
            let mut changed = serde_json::to_value(&prepared).unwrap();
            *changed.pointer_mut(pointer).unwrap() = json!("changed");
            let changed = serde_json::from_value(changed).unwrap();
            assert!(verify(&changed, &request, &response).is_err(), "{pointer}");
        }
        let mut changed = response;
        changed.request_id = "foreign".into();
        assert!(verify(&prepared, &request, &changed).is_err());
    }
}
