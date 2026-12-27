//! Background device authentication. Only normalized effects cross into presentation.

use crate::setup_steps::failure_reason;
use bcode_provider_auth_models::{
    AuthFlowEffect, AuthFlowOperation, AuthFlowRequest, AuthFlowResponse, AuthFlowStatus,
    AuthMethodContribution, auth_contract,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Duration;
use zeroize::Zeroizing;

/// Upper bound on hidden pasted input, matching the auth contract's text bound.
const MAX_PASTE_BYTES: usize = 4096;

pub fn pool_compatibility(
    host: &bcode_plugin::PluginHost,
    provider: &bcode_plugin::RegisteredAuthProvider,
) -> Result<Option<bcode_provider_auth_models::AuthPoolCompatibility>, &'static str> {
    use bcode_provider_auth_models::auth_contract::client;
    pool_compatibility_response(host.invoke_endpoint::<client::PoolCompatibilityEndpoint>(
        &provider.plugin_id,
        &client::PoolCompatibilityRequest {
            request: bcode_provider_auth_models::AuthPoolCompatibilityRequest {
                schema_version: 1,
                provider_id: provider.contribution.provider_id.clone(),
            },
        },
    ))
}

fn pool_compatibility_response(
    response: Result<
        bcode_provider_auth_models::AuthPoolCompatibility,
        bcode_plugin::PluginServiceCallError,
    >,
) -> Result<Option<bcode_provider_auth_models::AuthPoolCompatibility>, &'static str> {
    match response {
        Ok(compatibility) => {
            let compatibility: bcode_provider_auth_models::AuthPoolCompatibility = compatibility;
            compatibility.validate().map_err(
                |_| "Authentication pool compatibility is malformed; credentials were not changed.",
            )?;
            Ok(Some(compatibility))
        }
        Err(error) if error.is_unsupported() => Ok(None),
        Err(bcode_plugin::PluginServiceCallError::Service { code, .. })
            if code == "unsupported_provider" =>
        {
            Ok(None)
        }
        Err(_) => Err(
            "Authentication pool compatibility could not be validated; credentials were not changed.",
        ),
    }
}

pub fn completion_message(result: &bcode_provider_auth::enrollment::EnrollmentResult) -> String {
    result.pool.as_ref().map_or_else(
        || "No auth pool enrollment (standalone).".to_owned(),
        |pool| {
            format!(
                "Auth pool '{pool}': {} ({}).",
                if result.joined {
                    "joined"
                } else {
                    "already a member"
                },
                if result.automatic {
                    "automatic"
                } else {
                    "manual"
                },
            )
        },
    )
}

pub enum LoginUpdate {
    Progress(Vec<String>, bool),
    Succeeded,
    Prompt(AuthFlowEffect),
    /// Offer (or withdraw) an optional hidden paste while sign-in keeps polling.
    Paste(Option<AuthFlowEffect>),
}

struct LoginChannel {
    updates: mpsc::SyncSender<LoginUpdate>,
    answers: mpsc::Receiver<String>,
    pastes: mpsc::Receiver<Zeroizing<String>>,
}

pub struct DeviceLogin {
    pub prompt: Option<AuthFlowEffect>,
    pub answer: String,
    answers: mpsc::SyncSender<String>,
    /// Optional cross-device paste offer; never blocks sign-in.
    pub paste: Option<AuthFlowEffect>,
    /// Hidden pasted value; presentation shows only its length.
    pub paste_value: Zeroizing<String>,
    pastes: mpsc::SyncSender<Zeroizing<String>>,
    pub lines: Vec<String>,
    pub terminal: bool,
    pub succeeded: bool,
    cancel: Arc<AtomicBool>,
    updates: mpsc::Receiver<LoginUpdate>,
}

impl DeviceLogin {
    pub fn start(provider: String, method: String, profile: String, vault: String) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (send, updates) = mpsc::sync_channel(8);
        let (answers, receive_answers) = mpsc::sync_channel(1);
        let (pastes, receive_pastes) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let channel = LoginChannel {
                updates: send,
                answers: receive_answers,
                pastes: receive_pastes,
            };
            let result = run(
                &provider,
                &method,
                &profile,
                &vault,
                &worker_cancel,
                &channel,
            );
            let update = match result {
                Ok(()) => LoginUpdate::Succeeded,
                Err(message) => LoginUpdate::Progress(vec![message], true),
            };
            let _ = channel.updates.send(update);
        });
        Self {
            prompt: None,
            answer: String::new(),
            answers,
            paste: None,
            paste_value: Zeroizing::default(),
            pastes,
            lines: vec!["Starting sign-in… Cancel stops sign-in.".to_owned()],
            terminal: false,
            succeeded: false,
            cancel,
            updates,
        }
    }

    pub fn refresh(&mut self) {
        loop {
            let update = match self.updates.try_recv() {
                Ok(update) => update,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    if !self.terminal {
                        self.lines = vec![
                            "Sign-in stopped unexpectedly. Return to method selection and retry."
                                .to_owned(),
                        ];
                        self.terminal = true;
                        self.prompt = None;
                        self.answer.clear();
                        self.withdraw_paste();
                    }
                    break;
                }
            };
            if self.terminal {
                continue;
            }
            match update {
                LoginUpdate::Succeeded => {
                    self.lines
                        .push("Account connected. Confirm to return to setup.".to_owned());
                    self.terminal = true;
                    self.succeeded = true;
                    self.prompt = None;
                    self.answer.clear();
                    self.withdraw_paste();
                }
                LoginUpdate::Progress(lines, terminal) => {
                    self.lines = lines;
                    self.terminal = terminal;
                    if terminal {
                        self.prompt = None;
                        self.answer.clear();
                        self.withdraw_paste();
                    }
                }
                LoginUpdate::Prompt(prompt) => {
                    self.prompt = Some(prompt);
                    self.answer.clear();
                }
                LoginUpdate::Paste(Some(paste)) => self.paste = Some(paste),
                LoginUpdate::Paste(None) => self.withdraw_paste(),
            }
        }
    }

    #[cfg(test)]
    pub fn failed_for_test() -> Self {
        let (send, updates) = mpsc::channel();
        let (answers, _) = mpsc::sync_channel(1);
        let (pastes, _) = mpsc::sync_channel(1);
        send.send(LoginUpdate::Progress(
            vec!["Sign-in request failed".to_owned()],
            true,
        ))
        .expect("send");
        Self {
            prompt: None,
            answer: String::new(),
            answers,
            paste: None,
            paste_value: Zeroizing::default(),
            pastes,
            lines: Vec::new(),
            terminal: false,
            succeeded: false,
            cancel: Arc::new(AtomicBool::new(false)),
            updates,
        }
    }

    pub fn submit_answer(&mut self) {
        if let Some(prompt) = &self.prompt {
            if prompt.validate_answer(&self.answer).is_err() {
                self.lines = vec!["Choose an offered answer or enter a valid response.".to_owned()];
            } else if self.answers.try_send(self.answer.clone()).is_ok() {
                self.prompt = None;
                self.answer.clear();
            }
        }
    }

    /// Append typed or pasted characters to the hidden paste field, bounded by bytes.
    pub fn extend_paste(&mut self, text: &str) {
        for character in text.chars().filter(|character| !character.is_control()) {
            if self.paste_value.len() + character.len_utf8() > MAX_PASTE_BYTES {
                break;
            }
            self.paste_value.push(character);
        }
    }

    /// Hand the hidden paste to the sign-in worker; it is submitted on the next poll.
    pub fn submit_paste(&mut self) {
        let Some(paste) = &self.paste else {
            return;
        };
        if paste.validate_answer(&self.paste_value).is_err() {
            return;
        }
        let value = std::mem::take(&mut self.paste_value);
        if self.pastes.try_send(value).is_ok() {
            self.lines.push("Checking the pasted address…".to_owned());
        }
    }

    fn withdraw_paste(&mut self) {
        self.paste = None;
        self.paste_value.clear();
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }
}
impl Drop for DeviceLogin {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn load_config() -> Result<bcode_config::BcodeConfig, String> {
    bcode_config::load_config()
        .map_err(|error| format!("Cannot load configuration: {}", failure_reason(&error)))
}

fn run(
    provider_id: &str,
    method_id: &str,
    profile: &str,
    vault: &str,
    cancel: &AtomicBool,
    send: &LoginChannel,
) -> Result<(), String> {
    let config = load_config()?;
    let selection =
        bcode_config::plugin_selection_with_default_plugin_ids(&config, std::iter::empty::<&str>());
    let mut host = crate::load_local_plugin_host(&selection, &crate::static_bundled_plugins())
        .map_err(|error| {
            format!(
                "Cannot load authentication providers: {}",
                failure_reason(&error)
            )
        })?;
    let result = flow(&host, provider_id, method_id, profile, vault, cancel, send);
    let cleanup = host
        .deactivate_all()
        .map_err(|_| "Authentication provider cleanup failed.".to_owned());
    result.and(cleanup)
}

fn flow(
    host: &bcode_plugin::PluginHost,
    provider_id: &str,
    method_id: &str,
    profile: &str,
    vault: &str,
    cancel: &AtomicBool,
    send: &LoginChannel,
) -> Result<(), String> {
    let config = load_config()?;
    let provider = host
        .auth_provider_registry()
        .get(provider_id)
        .ok_or("Unknown authentication provider.")?;
    let method = provider
        .contribution
        .methods
        .iter()
        .find(|method| method.method_id() == method_id)
        .ok_or("Unknown authentication method.")?;
    let AuthMethodContribution::Interactive { .. } = method else {
        return Err("Select a device/browser authentication method.".to_owned());
    };
    let runtime = bcode_config::try_load_runtime_auth_subscriptions().map_err(|_| {
        "Authentication metadata is unreadable or unsupported. Inspect authentication state before signing in; existing credentials were not changed."
    })?;
    let compatibility = pool_compatibility(host, provider)?;
    let plan = bcode_provider_auth::enrollment::plan(
        &config,
        &runtime,
        &provider.contribution,
        &provider.plugin_id,
        method_id,
        bcode_provider_auth::enrollment::EnrollmentDestination {
            profile: (!profile.is_empty()).then(|| profile.to_owned()),
            vault: (!vault.is_empty()).then(|| vault.into()),
            recipient_key: None,
        },
        bcode_provider_auth::enrollment::PoolEnrollment::Automatic,
        compatibility.as_ref(),
    )
    .map_err(|error| {
        format!(
            "Authentication profile is inconsistent: {}",
            failure_reason(&error)
        )
    })?;
    let prepared = &plan.prepared;
    let mut request = begin_request(provider_id, method_id, &prepared.resolved.profile_name);
    let mut browser = super::auth_browser::AuthBrowser::new(
        config
            .onboarding
            .browser_opening_enabled(&bcode_config::ProcessConfigEnvironment),
    );
    let mut domain_flow = bcode_provider_auth::interactive::InteractiveEnrollment::new(
        provider_id.to_owned(),
        method_id.to_owned(),
        prepared.resolved.profile_name.clone(),
    );
    let mut display = vec!["Waiting for sign-in… Cancel stops sign-in.".to_owned()];
    let mut offered_paste: Option<AuthFlowEffect> = None;
    loop {
        if cancel.load(Ordering::Acquire) {
            request.operation = AuthFlowOperation::Cancel;
        }
        let response =
            exchange_flow_request(host, &provider.plugin_id, &mut request, cancel, send)?;
        let failure = failure_message(&response);
        let progress = domain_flow.accept(response)?;
        match progress.status {
            AuthFlowStatus::Succeeded => {
                let lifecycle = bcode_provider_auth::lifecycle::AuthVaultLifecycle::new(
                    &prepared.resolved,
                    provider_id,
                    &provider.plugin_id,
                    method,
                )
                .map_err(|_| "Profile ownership mismatch.")?;
                lifecycle
                    .replace_owned(domain_flow.take_credentials())
                    .map_err(|error| {
                        format!(
                            "Sign-in succeeded but secure storage failed: {}",
                            failure_reason(&error)
                        )
                    })?;
                let completion = bcode_provider_auth::enrollment::complete(&plan)
                    .map_err(|_| "Credentials saved but authentication metadata publication failed. Inspect authentication state before retrying; do not repeat sign-in merely to repair metadata.")?;
                let _ = send.updates.send(LoginUpdate::Progress(
                    vec![completion_message(&completion)],
                    false,
                ));
                return Ok(());
            }
            AuthFlowStatus::Failed => return Err(failure),
            AuthFlowStatus::Cancelled => return Err("Sign-in cancelled.".to_owned()),
            AuthFlowStatus::Pending => {}
        }
        answer_prompts(&progress.effects, &mut domain_flow, send, cancel)?;
        let paste = offer_paste(&progress.effects, &mut offered_paste, send);
        let wait = present_progress(progress.effects, &mut display, &mut browser, send);
        if let Some(value) = wait_for_paste_or_cancel(wait, paste.is_some(), send, cancel)
            && let Some(paste) = &paste
        {
            domain_flow.answer(paste, value.to_string())?;
        }
        request = domain_flow.request()?.clone();
    }
}

/// The provider's own words about a failed sign-in; its diagnostics are declared non-secret.
fn failure_message(response: &AuthFlowResponse) -> String {
    let reasons = response
        .diagnostics
        .iter()
        .flat_map(|diagnostic| {
            std::iter::once(diagnostic.message.as_str()).chain(diagnostic.remediation.as_deref())
        })
        .collect::<Vec<_>>();
    if reasons.is_empty() {
        "Sign-in failed or expired. The provider gave no reason.".to_owned()
    } else {
        failure_reason(&reasons.join("\n"))
    }
}

type FlowEndpoint = auth_contract::client::FlowEndpoint;

fn exchange_flow_request(
    host: &bcode_plugin::PluginHost,
    plugin_id: &str,
    request: &mut AuthFlowRequest,
    cancel: &AtomicBool,
    send: &LoginChannel,
) -> Result<AuthFlowResponse, &'static str> {
    request
        .validate()
        .map_err(|_| "Invalid authentication request.")?;
    let response = host
        .invoke_endpoint::<FlowEndpoint>(
            plugin_id,
            &auth_contract::client::FlowRequest {
                request: request.clone(),
            },
        )
        .map_err(|error| report_request_failure(&error, send))?;
    response
        .validate()
        .map_err(|_| "Provider returned an invalid authentication response.")?;
    if cancel.load(Ordering::Acquire) {
        if request.operation != AuthFlowOperation::Cancel {
            request.operation = AuthFlowOperation::Cancel;
            request.state = response.state;
            let _ = host.invoke_endpoint::<FlowEndpoint>(
                plugin_id,
                &auth_contract::client::FlowRequest {
                    request: request.clone(),
                },
            );
        }
        return Err("Sign-in cancelled; credentials were not saved.");
    }
    Ok(response)
}

/// Present the effects and return the provider-requested wait in milliseconds.
fn present_progress(
    effects: Vec<AuthFlowEffect>,
    display: &mut Vec<String>,
    browser: &mut super::auth_browser::AuthBrowser,
    send: &LoginChannel,
) -> u64 {
    let wait = adapt_effects(effects, display, browser);
    let _ = send
        .updates
        .try_send(LoginUpdate::Progress(display.clone(), false));
    wait
}

/// Track the provider's optional paste offer, notifying the view only when it changes.
fn offer_paste(
    effects: &[AuthFlowEffect],
    offered: &mut Option<AuthFlowEffect>,
    send: &LoginChannel,
) -> Option<AuthFlowEffect> {
    let current = effects
        .iter()
        .find(|effect| matches!(effect, AuthFlowEffect::PasteInput { .. }))
        .cloned();
    if current != *offered {
        let _ = send.updates.send(LoginUpdate::Paste(current.clone()));
        offered.clone_from(&current);
    }
    current
}

/// Wait out the provider poll interval, ending early on cancellation or a submitted paste.
fn wait_for_paste_or_cancel(
    wait: u64,
    accepting: bool,
    send: &LoginChannel,
    cancel: &AtomicBool,
) -> Option<Zeroizing<String>> {
    for _ in 0..wait.div_ceil(100) {
        if cancel.load(Ordering::Acquire) {
            return None;
        }
        if accepting {
            match send.pastes.recv_timeout(Duration::from_millis(100)) {
                Ok(value) => return Some(value),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {}
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

fn answer_prompts(
    effects: &[AuthFlowEffect],
    flow: &mut bcode_provider_auth::interactive::InteractiveEnrollment,
    channel: &LoginChannel,
    cancel: &AtomicBool,
) -> Result<(), &'static str> {
    for effect in effects
        .iter()
        .filter(|effect| matches!(effect, AuthFlowEffect::Prompt { .. }))
    {
        channel
            .updates
            .send(LoginUpdate::Prompt(effect.clone()))
            .map_err(|_| "Authentication view closed")?;
        loop {
            if cancel.load(Ordering::Acquire) {
                return Ok(());
            }
            match channel.answers.recv_timeout(Duration::from_millis(100)) {
                Ok(answer) => {
                    flow.answer(effect, answer)?;
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("Authentication view closed");
                }
            }
        }
    }
    Ok(())
}

fn report_request_failure(
    error: &bcode_plugin::PluginServiceCallError,
    channel: &LoginChannel,
) -> &'static str {
    let mut lines = vec![login_request_failure(error).to_owned()];
    if let bcode_plugin::PluginServiceCallError::Service { code, .. } = error
        && code.len() <= 64
        && code
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        lines.push(format!("Authentication error code: {code}"));
    }
    let _ = channel.updates.send(LoginUpdate::Progress(lines, true));
    login_request_failure(error)
}

const fn login_request_failure(error: &bcode_plugin::PluginServiceCallError) -> &'static str {
    match error {
        bcode_plugin::PluginServiceCallError::Invoke(_) => {
            "Authentication plugin could not be invoked. Return to connection setup and check that the provider is enabled."
        }
        bcode_plugin::PluginServiceCallError::Service { .. } => {
            "The authentication provider rejected or could not complete the request. Try again or go back to choose another sign-in method."
        }
        bcode_plugin::PluginServiceCallError::RequestEncode(_)
        | bcode_plugin::PluginServiceCallError::ResponseDecode(_) => {
            "Authentication protocol mismatch. Update the provider plugin and retry."
        }
    }
}

fn begin_request(provider_id: &str, method_id: &str, profile: &str) -> AuthFlowRequest {
    AuthFlowRequest {
        schema_version: bcode_provider_auth_models::AUTH_FLOW_SCHEMA_VERSION,
        provider_id: provider_id.to_owned(),
        method_id: method_id.to_owned(),
        profile: profile.to_owned(),
        operation: AuthFlowOperation::Begin,
        state: None,
        input: None,
        verify: false,
        revoke: false,
    }
}

fn open_effect_urls(
    effects: &[AuthFlowEffect],
    browser: &mut super::auth_browser::AuthBrowser,
) -> bool {
    effects
        .iter()
        .filter_map(|effect| match effect {
            AuthFlowEffect::OpenBrowser { url } => Some(url.as_str()),
            AuthFlowEffect::DisplayDeviceCode {
                verification_url, ..
            } => Some(verification_url.as_str()),
            _ => None,
        })
        .map(|url| !browser.open(url))
        .collect::<Vec<_>>()
        .into_iter()
        .any(|failed| failed)
}

fn present_effects(effects: Vec<AuthFlowEffect>, display: &mut Vec<String>) -> u64 {
    let mut wait = 1000;
    for effect in effects {
        match effect {
            AuthFlowEffect::DisplayDeviceCode {
                verification_url,
                user_code,
                ..
            } => {
                *display = vec![
                    "Open this URL in your browser:".to_owned(),
                    verification_url,
                    format!("Device code: {user_code}"),
                    "Waiting for authorization… Cancel stops sign-in.".to_owned(),
                ];
            }
            AuthFlowEffect::OpenBrowser { url } => {
                *display = vec![
                    "Open this URL in your browser:".to_owned(),
                    url,
                    "Waiting for authorization… Cancel stops sign-in.".to_owned(),
                ];
            }
            AuthFlowEffect::Wait { millis } => wait = millis.max(100),
            AuthFlowEffect::Message { message } => {
                if display.len() < 8 {
                    display.push(message);
                }
            }
            AuthFlowEffect::Prompt { .. } | AuthFlowEffect::PasteInput { .. } => {}
        }
    }
    wait
}

fn adapt_effects(
    effects: Vec<AuthFlowEffect>,
    display: &mut Vec<String>,
    browser: &mut super::auth_browser::AuthBrowser,
) -> u64 {
    let browser_failed = open_effect_urls(&effects, browser);
    let wait = present_effects(effects, display);
    if browser_failed {
        display.push(
            "Browser could not open. Copy the URL above; sign-in is still waiting.".to_owned(),
        );
    }
    wait
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_pool_capability_accepts_only_explicitly_unsupported_services() {
        for code in [
            "unsupported_interface",
            "unsupported_service_interface",
            "unsupported_operation",
            "unsupported_provider",
        ] {
            assert!(
                pool_compatibility_response(Err(bcode_plugin::PluginServiceCallError::Service {
                    code: code.to_owned(),
                    message: "unsupported".to_owned(),
                },))
                .unwrap()
                .is_none()
            );
        }
        assert!(
            pool_compatibility_response(Err(bcode_plugin::PluginServiceCallError::Invoke(
                bcode_plugin::PluginLoadError::ServiceNotRegistered(
                    bcode_provider_auth_models::auth_contract::INTERFACE_ID_STR.to_owned(),
                ),
            ),))
            .unwrap()
            .is_none()
        );
        assert_eq!(
            pool_compatibility_response(Err(bcode_plugin::PluginServiceCallError::Service {
                code: "internal_error".to_owned(),
                message: "private plugin diagnostic".to_owned(),
            },))
            .unwrap_err(),
            "Authentication pool compatibility could not be validated; credentials were not changed."
        );
        let valid = bcode_provider_auth_models::AuthPoolCompatibility {
            schema_version: 1,
            provider_id: "example".to_owned(),
            group: "subscription".to_owned(),
            methods: vec!["device".to_owned()],
        };
        assert_eq!(
            pool_compatibility_response(Ok(valid.clone())).unwrap(),
            Some(valid.clone())
        );
        assert!(
            pool_compatibility_response(Ok(bcode_provider_auth_models::AuthPoolCompatibility {
                schema_version: 99,
                ..valid
            }))
            .is_err()
        );
    }

    #[test]
    fn completion_reports_pool_policy_and_survives_success_update() {
        let result = bcode_provider_auth::enrollment::EnrollmentResult {
            profile: "account".to_owned(),
            pool: Some("subscriptions".to_owned()),
            automatic: true,
            joined: true,
        };
        let message = completion_message(&result);
        assert!(message.contains("subscriptions"));
        assert!(message.contains("joined (automatic)"));
        let manual = bcode_provider_auth::enrollment::EnrollmentResult {
            automatic: false,
            joined: false,
            ..result
        };
        assert!(completion_message(&manual).contains("already a member (manual)"));
        let standalone = bcode_provider_auth::enrollment::EnrollmentResult {
            pool: None,
            ..manual
        };
        assert!(completion_message(&standalone).contains("standalone"));

        let mut login = DeviceLogin::failed_for_test();
        let (send, updates) = mpsc::channel();
        login.updates = updates;
        login.terminal = false;
        send.send(LoginUpdate::Progress(vec![message.clone()], false))
            .unwrap();
        send.send(LoginUpdate::Succeeded).unwrap();
        login.refresh();
        assert!(login.succeeded);
        assert!(login.lines.contains(&message));
    }

    #[test]
    fn terminal_progress_cannot_be_reopened_by_late_updates() {
        let (send, updates) = mpsc::channel();
        let (answers, _) = mpsc::sync_channel(1);
        let (pastes, _) = mpsc::sync_channel(1);
        let mut login = DeviceLogin {
            prompt: None,
            answer: String::new(),
            answers,
            paste: None,
            paste_value: Zeroizing::default(),
            pastes,
            lines: Vec::new(),
            terminal: false,
            succeeded: false,
            cancel: Arc::new(AtomicBool::new(false)),
            updates,
        };
        send.send(LoginUpdate::Progress(vec!["Completed".to_owned()], true))
            .unwrap();
        send.send(LoginUpdate::Progress(vec!["Pending".to_owned()], false))
            .unwrap();
        login.refresh();
        assert!(login.terminal);
        assert_eq!(login.lines, vec!["Completed"]);
    }

    #[test]
    fn success_is_explicit_and_stale_failure_cannot_replace_it() {
        let mut login = DeviceLogin::failed_for_test();
        let (send, updates) = mpsc::channel();
        login.updates = updates;
        send.send(LoginUpdate::Succeeded).unwrap();
        send.send(LoginUpdate::Progress(
            vec!["stale failure".to_owned()],
            true,
        ))
        .unwrap();
        login.refresh();
        assert!(login.succeeded);
        assert!(login.terminal);
        assert!(
            login
                .lines
                .iter()
                .any(|line| line.contains("Account connected"))
        );
    }

    #[test]
    fn browser_effect_is_presented_without_terminal_handoff() {
        let mut lines = Vec::new();
        let wait = present_effects(
            vec![AuthFlowEffect::OpenBrowser {
                url: "https://example.com/verify".to_owned(),
            }],
            &mut lines,
        );
        assert!(
            lines
                .iter()
                .any(|line| line == "https://example.com/verify")
        );
        assert!(wait > 0);
    }

    #[test]
    fn prompt_answer_is_validated_and_delivered_without_stdin() {
        let (send, updates) = mpsc::channel();
        let (answers, received) = mpsc::sync_channel(1);
        let (pastes, _) = mpsc::sync_channel(1);
        let mut login = DeviceLogin {
            prompt: None,
            answer: String::new(),
            answers,
            paste: None,
            paste_value: Zeroizing::default(),
            pastes,
            lines: Vec::new(),
            terminal: false,
            succeeded: false,
            cancel: Arc::new(AtomicBool::new(false)),
            updates,
        };
        send.send(LoginUpdate::Prompt(AuthFlowEffect::Prompt {
            prompt_id: "account".to_owned(),
            message: "Choose account".to_owned(),
            choices: vec!["work".to_owned(), "personal".to_owned()],
        }))
        .unwrap();
        login.refresh();
        login.answer = "invalid".to_owned();
        login.submit_answer();
        assert!(received.try_recv().is_err());
        assert!(login.prompt.is_some());
        login.answer = "work".to_owned();
        login.submit_answer();
        assert_eq!(received.try_recv().unwrap(), "work");
        assert!(login.prompt.is_none());
    }

    fn test_channel() -> (
        LoginChannel,
        mpsc::Receiver<LoginUpdate>,
        mpsc::SyncSender<Zeroizing<String>>,
    ) {
        let (updates, received_updates) = mpsc::sync_channel(8);
        let (_, answers) = mpsc::sync_channel(1);
        let (pastes, received_pastes) = mpsc::sync_channel(1);
        (
            LoginChannel {
                updates,
                answers,
                pastes: received_pastes,
            },
            received_updates,
            pastes,
        )
    }

    #[test]
    fn cancellation_interrupts_provider_wait() {
        let (channel, _updates, _pastes) = test_channel();
        let cancel = AtomicBool::new(true);
        let start = std::time::Instant::now();
        assert!(wait_for_paste_or_cancel(300_000, true, &channel, &cancel).is_none());
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn submitted_paste_ends_the_provider_wait_early() {
        let (channel, _updates, pastes) = test_channel();
        pastes
            .send(Zeroizing::new("http://localhost/cb".to_owned()))
            .unwrap();
        let start = std::time::Instant::now();
        let value = wait_for_paste_or_cancel(300_000, true, &channel, &AtomicBool::new(false));
        assert_eq!(
            value.as_deref().map(String::as_str),
            Some("http://localhost/cb")
        );
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn paste_offer_is_announced_once_and_withdrawn_when_absent() {
        let (channel, updates, _pastes) = test_channel();
        let paste = AuthFlowEffect::PasteInput {
            prompt_id: "callback_url".to_owned(),
            message: "Paste the redirected address".to_owned(),
        };
        let mut offered = None;
        let effects = [paste.clone(), AuthFlowEffect::Wait { millis: 1 }];
        assert_eq!(
            offer_paste(&effects, &mut offered, &channel),
            Some(paste.clone())
        );
        assert_eq!(offer_paste(&effects, &mut offered, &channel), Some(paste));
        assert_eq!(offer_paste(&[], &mut offered, &channel), None);
        let announced = updates.try_iter().collect::<Vec<_>>();
        assert!(matches!(
            announced.as_slice(),
            [LoginUpdate::Paste(Some(_)), LoginUpdate::Paste(None)]
        ));
    }

    #[test]
    fn hidden_paste_is_bounded_validated_and_delivered_once() {
        let (send, updates) = mpsc::channel();
        let (answers, _) = mpsc::sync_channel(1);
        let (pastes, received) = mpsc::sync_channel(1);
        let mut login = DeviceLogin {
            prompt: None,
            answer: String::new(),
            answers,
            paste: None,
            paste_value: Zeroizing::default(),
            pastes,
            lines: Vec::new(),
            terminal: false,
            succeeded: false,
            cancel: Arc::new(AtomicBool::new(false)),
            updates,
        };
        login.extend_paste("ignored without an offer");
        login.paste_value.clear();
        login.submit_paste();
        assert!(received.try_recv().is_err());
        send.send(LoginUpdate::Paste(Some(AuthFlowEffect::PasteInput {
            prompt_id: "callback_url".to_owned(),
            message: "Paste".to_owned(),
        })))
        .unwrap();
        login.refresh();
        login.submit_paste();
        assert!(received.try_recv().is_err(), "blank paste must not submit");
        login.extend_paste(&"é".repeat(MAX_PASTE_BYTES));
        assert!(login.paste_value.len() <= MAX_PASTE_BYTES);
        login.paste_value.clear();
        login.extend_paste("http://localhost/cb?code=c\n");
        login.submit_paste();
        assert_eq!(
            received.try_recv().unwrap().as_str(),
            "http://localhost/cb?code=c"
        );
        assert!(login.paste_value.is_empty());
        send.send(LoginUpdate::Progress(vec!["done".to_owned()], true))
            .unwrap();
        login.refresh();
        assert!(login.paste.is_none());
    }
}
