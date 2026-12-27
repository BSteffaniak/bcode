//! Native authentication on a dedicated app-server, in the same `CODEX_HOME` namespace.
use crate::recovery::{REAP_WAIT, wait_reaped};
use crate::transport::{AppServer, CodexError, Launch};
use bcode_harness_models::{HarnessAuthBinding, HarnessAuthStep};
use bcode_provider_auth_models::managed::{
    AuthCustodyMode, AuthNamespace, AuthReadiness, ManagedAuthFailure, ManagedAuthStatus,
    SensitiveAuthInteraction,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::time::Instant;

struct AuthFlow {
    login_id: String,
    completion: Option<bool>,
    terminal: Option<ManagedAuthStatus>,
}

/// Ephemeral native login coordinator, never persisted or replayed after daemon restart.
pub struct CodexAuth {
    launch: Launch,
    server: AppServer,
    binding: HarnessAuthBinding,
    flows: BTreeMap<String, AuthFlow>,
    ephemeral_verified: bool,
    /// When the calls of the current step must have ended; see [`Self::end_by`].
    deadline: Option<Instant>,
}
impl CodexAuth {
    /// Flag set once the login's native process has been physically reaped.
    pub(crate) fn reap_flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.server.reap_flag()
    }

    /// Start native auth inspection in an explicitly admitted namespace.
    ///
    /// # Errors
    /// Rejects namespace mismatch, incompatible config or transport errors.
    pub fn open(launch: &Launch, binding: HarnessAuthBinding) -> Result<Self, CodexError> {
        Self::open_until(launch, binding, None)
    }

    /// Like [`Self::open`], as part of a step whose native calls together end by `deadline`.
    ///
    /// # Errors
    /// As [`Self::open`]; also fails if the app-server is not ready by `deadline`.
    pub fn open_until(
        launch: &Launch,
        binding: HarnessAuthBinding,
        deadline: Option<Instant>,
    ) -> Result<Self, CodexError> {
        binding.validate().map_err(|_| CodexError::Configuration)?;
        if binding.credential_namespace != launch.codex_home.to_string_lossy()
            || (binding.custody == AuthCustodyMode::VaultManaged && !launch.ephemeral_credentials)
        {
            return Err(CodexError::Configuration);
        }
        let (server, ephemeral_verified) = Self::connect(launch, deadline)?;
        Ok(Self {
            launch: launch.clone(),
            server,
            binding,
            flows: BTreeMap::new(),
            ephemeral_verified,
            deadline,
        })
    }

    /// Let the native calls of the next step, including the start of another app-server, together
    /// end by `deadline`. Without it, each call may take the launch's whole timeout.
    pub const fn end_by(&mut self, deadline: Instant) {
        self.deadline = Some(deadline);
        self.server.set_deadline(deadline);
    }

    /// Start an app-server and report whether its credential storage is verified as ephemeral.
    fn connect(
        launch: &Launch,
        deadline: Option<Instant>,
    ) -> Result<(AppServer, bool), CodexError> {
        let mut server = AppServer::spawn_until(launch, deadline)?;
        server.initialize(launch)?;
        let ephemeral_verified = if launch.ephemeral_credentials {
            let config = server.call(
                "config/read",
                json!({"includeLayers":false,"cwd":launch.working_directory}),
            )?;
            if config["config"]["cli_auth_credentials_store"].as_str() != Some("ephemeral")
                || config["config"]["model_provider"]
                    .as_str()
                    .or_else(|| config["config"]["modelProvider"].as_str())
                    != Some("openai")
                || !config["config"]["model_providers"]["openai"].is_null()
                || !config["config"]["modelProviders"]["openai"].is_null()
            {
                return Err(CodexError::Configuration);
            }
            true
        } else {
            false
        };
        Ok((server, ephemeral_verified))
    }

    /// End the unfinished login of an app-server that is gone, and report whether it is gone.
    ///
    /// Codex runs a login inside its app-server, so once that process is reaped the login cannot
    /// finish any more. What it did before is unknown, hence blocked as uncertain.
    ///
    /// # Errors
    /// Uncertain while a closed app-server is not yet known to have ended.
    fn settle_lost_server(&mut self) -> Result<bool, CodexError> {
        let (_, closed) = self.server.health()?;
        if !closed {
            return Ok(false);
        }
        if !wait_reaped(&self.server.reap_flag(), Instant::now() + REAP_WAIT) {
            return Err(CodexError::Uncertain);
        }
        let lost = self.status_value(AuthReadiness::Blocked {
            failure: ManagedAuthFailure::Uncertain,
        });
        for flow in self.flows.values_mut() {
            flow.terminal.get_or_insert_with(|| lost.clone());
        }
        Ok(true)
    }

    /// Replace an app-server that is gone, so that its end does not block what follows.
    fn ensure_server(&mut self) -> Result<(), CodexError> {
        if self.settle_lost_server()? {
            (self.server, self.ephemeral_verified) = Self::connect(&self.launch, self.deadline)?;
        }
        Ok(())
    }

    /// Inspect local readiness; refresh is not remote verification.
    ///
    /// # Errors
    /// Returns normalized transport or protocol failures without native account details.
    pub fn status(&mut self) -> Result<ManagedAuthStatus, CodexError> {
        self.ensure_server()?;
        let mut result = self
            .server
            .call("account/read", json!({"refreshToken":false}))?;
        // A native configuration that needs no OpenAI login (a configured custom provider)
        // is locally ready even without an account.
        let ready = result
            .get("account")
            .ok_or(CodexError::Protocol)?
            .is_object()
            || result["requiresOpenaiAuth"] == false;
        crate::transport::wipe_value(&mut result);
        Ok(self.status_value(if ready {
            AuthReadiness::Ready
        } else {
            AuthReadiness::LoginRequired
        }))
    }

    fn status_value(&self, readiness: AuthReadiness) -> ManagedAuthStatus {
        ManagedAuthStatus {
            namespace: AuthNamespace {
                plugin_id: "bcode.codex-harness".to_owned(),
                credential_namespace: self.binding.credential_namespace.clone(),
            },
            custody: self.binding.custody,
            readiness,
        }
    }

    /// Begin supported native browser/device login. Sensitive URL/code is returned only as an auth effect.
    ///
    /// A login that Codex refuses to start is a complete step, blocked as rejected: nothing is
    /// in progress, and another flow may begin. The same holds, blocked as uncertain, if no usable
    /// reply arrives: the app-server is then ended, and the login with it.
    ///
    /// # Errors
    /// Rejects wrong custody, unsupported methods, duplicate flows or an app-server that cannot
    /// be started or ended. Also fails while another flow is unfinished.
    pub fn begin(&mut self, flow_id: &str, method: &str) -> Result<HarnessAuthStep, CodexError> {
        if self.binding.custody != AuthCustodyMode::NativeManaged {
            return Err(CodexError::Unsupported);
        }
        if self.flows.contains_key(flow_id) {
            return Err(CodexError::Stale);
        }
        self.ensure_server()?;
        if self.flows.values().any(|flow| flow.terminal.is_none()) {
            return Err(CodexError::Uncertain);
        }
        // Keep at most the current flow/last terminal reply, not a lifetime auth journal.
        self.flows.clear();
        let kind = match method {
            "browser" => "chatgpt",
            "device" => "chatgptDeviceCode",
            _ => return Err(CodexError::Unsupported),
        };
        // Retain uncertainty BEFORE delivery. Never restart a lost-ack login implicitly.
        self.flows.insert(
            flow_id.to_owned(),
            AuthFlow {
                login_id: String::new(),
                completion: None,
                terminal: None,
            },
        );
        match self.start_login(flow_id, kind) {
            Ok(step) => Ok(step),
            Err(CodexError::Rejected) => self.settle_rejected(flow_id),
            Err(_) => self.end_lost_login(flow_id),
        }
    }

    fn start_login(&mut self, flow_id: &str, kind: &str) -> Result<HarnessAuthStep, CodexError> {
        let mut result = self
            .server
            .call("account/login/start", json!({"type":kind}))?;
        let login_id = result["loginId"]
            .as_str()
            .ok_or(CodexError::Protocol)?
            .to_owned();
        let url = result["authUrl"]
            .as_str()
            .or_else(|| result["verificationUrl"].as_str())
            .ok_or(CodexError::Protocol)?;
        let interaction = SensitiveAuthInteraction::Browser {
            request_id: flow_id.to_owned(),
            url: url.to_owned(),
            user_code: result["userCode"].as_str().map(str::to_owned),
        };
        crate::transport::wipe_value(&mut result);
        if !interaction.is_valid() || login_id.len() > 256 {
            return Err(CodexError::Bounds);
        }
        self.flows.insert(
            flow_id.to_owned(),
            AuthFlow {
                login_id,
                completion: None,
                terminal: None,
            },
        );
        Ok(HarnessAuthStep {
            flow_id: flow_id.to_owned(),
            status: self.status_value(AuthReadiness::LoginRequired),
            interaction: Some(interaction),
            complete: false,
        })
    }

    /// Poll readiness only; native browser/device completion is owned by Codex.
    ///
    /// # Errors
    /// Unknown/restarted flows are rejected, never recreated. A flow whose completion may be lost
    /// to an event gap or closed transport ends, blocked as uncertain, once its app-server has
    /// ended; until then it fails as uncertain.
    pub fn poll(&mut self, flow_id: &str) -> Result<HarnessAuthStep, CodexError> {
        let flow = self.flows.get(flow_id).ok_or(CodexError::Stale)?;
        if let Some(status) = &flow.terminal {
            return Ok(HarnessAuthStep {
                flow_id: flow_id.to_owned(),
                status: status.clone(),
                interaction: None,
                complete: true,
            });
        }
        let login_id = flow.login_id.clone();
        if login_id.is_empty() {
            return self.end_lost_login(flow_id);
        }
        if flow.completion.is_none() {
            let (events, gap, closed) = self.server.events(128)?;
            let completed = events.iter().find(|event| {
                event["method"] == "account/login/completed"
                    && event["params"]["loginId"].as_str() == Some(login_id.as_str())
            });
            if completed.is_none() && (gap || closed) {
                return self.end_lost_login(flow_id);
            }
            if let Some(event) = completed {
                // Retain terminal evidence before any fallible follow-up status RPC.
                self.flows
                    .get_mut(flow_id)
                    .ok_or(CodexError::Stale)?
                    .completion = event["params"]["success"].as_bool();
            }
        }
        let completion = self.flows.get(flow_id).ok_or(CodexError::Stale)?.completion;
        let Some(success) = completion else {
            return Ok(HarnessAuthStep {
                flow_id: flow_id.to_owned(),
                status: self.status_value(AuthReadiness::LoginRequired),
                interaction: None,
                complete: false,
            });
        };
        // The correlated success is durable only for this live flow. Readiness reinspection
        // may fail, but must not erase this completion and wait for a second notification.
        if !success {
            return self.settle_rejected(flow_id);
        }
        let status = self
            .status()
            .unwrap_or_else(|_| self.status_value(AuthReadiness::Unknown));
        self.settle(flow_id, status)
    }

    /// End a login whose outcome can no longer be learned, by ending its app-server.
    fn end_lost_login(&mut self, flow_id: &str) -> Result<HarnessAuthStep, CodexError> {
        self.server.fence();
        self.settle_lost_server()?;
        self.poll(flow_id)
    }

    /// End a flow whose login Codex answered with a refusal.
    fn settle_rejected(&mut self, flow_id: &str) -> Result<HarnessAuthStep, CodexError> {
        let status = self.status_value(AuthReadiness::Blocked {
            failure: ManagedAuthFailure::Rejected,
        });
        self.settle(flow_id, status)
    }

    /// Retain `status` as the terminal outcome of a flow and report it.
    fn settle(
        &mut self,
        flow_id: &str,
        status: ManagedAuthStatus,
    ) -> Result<HarnessAuthStep, CodexError> {
        self.flows
            .get_mut(flow_id)
            .ok_or(CodexError::Stale)?
            .terminal = Some(status.clone());
        Ok(HarnessAuthStep {
            flow_id: flow_id.to_owned(),
            status,
            interaction: None,
            complete: true,
        })
    }

    /// Cancel exactly one live native login, fencing identity before send.
    /// `notFound` is returned as blocked/uncertain, never successful cancellation.
    ///
    /// # Errors
    /// Missing native acknowledgment identity is uncertain, not a cancellable fabricated flow.
    /// Also rejects unknown flows, and fails if the cancel call fails or returns an
    /// unrecognized status.
    pub fn cancel(&mut self, flow_id: &str) -> Result<HarnessAuthStep, CodexError> {
        let flow = self.flows.get(flow_id).ok_or(CodexError::Stale)?;
        if let Some(status) = &flow.terminal {
            return Ok(HarnessAuthStep {
                flow_id: flow_id.to_owned(),
                status: status.clone(),
                interaction: None,
                complete: true,
            });
        }
        let login_id = flow.login_id.clone();
        if login_id.is_empty() {
            return Err(CodexError::Uncertain);
        }
        // Fence before sending; lost ack never causes a second cancel RPC.
        let uncertain = self.status_value(AuthReadiness::Blocked {
            failure: ManagedAuthFailure::Uncertain,
        });
        self.flows
            .get_mut(flow_id)
            .ok_or(CodexError::Stale)?
            .terminal = Some(uncertain);
        let result = self
            .server
            .call("account/login/cancel", json!({"loginId":login_id}))?;
        let status = match result["status"].as_str() {
            Some("canceled") => self.status_value(AuthReadiness::LoginRequired),
            Some("notFound") => self.status_value(AuthReadiness::Blocked {
                failure: ManagedAuthFailure::Uncertain,
            }),
            _ => return Err(CodexError::Protocol),
        };
        self.settle(flow_id, status)
    }

    /// Deliver a host-scoped vault key only after native ephemeral storage is verified.
    /// Caller must route this exclusively through sensitive, trace-exempt auth transport.
    ///
    /// # Errors
    /// Rejects native/external custody, unverified ephemeral storage and invalid key bounds.
    /// Also fails if the native login or the following status read fails.
    pub fn vault_key(&mut self, key: &str) -> Result<ManagedAuthStatus, CodexError> {
        if self.binding.custody != AuthCustodyMode::VaultManaged
            || !self.ephemeral_verified
            || key.is_empty()
            || key.len() > 16 * 1024
        {
            return Err(CodexError::Configuration);
        }
        self.ensure_server()?;
        self.server
            .call("account/login/start", json!({"type":"apiKey","apiKey":key}))?;
        self.status()
    }
}
