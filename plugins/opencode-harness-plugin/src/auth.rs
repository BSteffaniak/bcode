//! `OpenCode`'s sign-ins: what it has, and a plan to add one in the user's own terminal. Bcode
//! never reads or copies `OpenCode`'s credentials.
use crate::config::Config;
use crate::models;
use crate::server::{FORWARDED_ENV, Launch, OpenCodeError, Server, base_config};
use bcode_harness_models::{
    HARNESS_SCHEMA_VERSION, HarnessInstance, HarnessLoginExecution, HarnessLoginMethod,
    HarnessLoginPlan, HarnessLoginReply, HarnessLoginRequest, HarnessNativeLoginState,
    HarnessSupportLevel,
};
use bcode_plugin_sdk::ProductInvocationContext;
use bcode_provider_auth_models::managed::{
    AuthCustodyMode, AuthNamespace, AuthReadiness, ManagedAuthStatus,
};
use bmux_plugin_sdk::author;
use serde_json::Value;
use std::collections::BTreeMap;

/// Method of the sign-in in the user's terminal.
pub const NATIVE_LOGIN_METHOD: &str = "native-login";

/// What an installed `OpenCode` has to work with.
#[derive(Debug, Clone)]
pub struct Offer {
    /// Installed version.
    pub version: String,
    /// Models as `OpenCode`'s API lists them.
    pub models: Vec<Value>,
    /// Whether any provider account is connected.
    pub has_account: bool,
}

impl Offer {
    /// Ask a server that is started for this and ended afterwards.
    ///
    /// # Errors
    /// See [`Server::start`].
    pub fn ask(launch: &Launch) -> Result<Self, OpenCodeError> {
        let directory = launch
            .working_directory
            .to_str()
            .ok_or(OpenCodeError::Configuration)?;
        let server = Server::start(launch, &base_config(launch, &[]))?;
        let models = models::list(&server, directory)?;
        let accounts = server
            .get("/api/integration", &[("location[directory]", directory)])
            .map_err(crate::server::CallError::read)?;
        Ok(Self {
            version: server.version().to_string(),
            models,
            has_account: accounts["data"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|account| {
                    account["connections"]
                        .as_array()
                        .is_some_and(|connections| !connections.is_empty())
                }),
        })
    }

    /// Whether `OpenCode` can work. It offers some models without any account.
    #[must_use]
    pub fn readiness(&self) -> AuthReadiness {
        if self.models.iter().any(|model| model["enabled"] != false) {
            AuthReadiness::Ready
        } else {
            AuthReadiness::LoginRequired
        }
    }
}

fn namespace(instance: &HarnessInstance) -> AuthNamespace {
    AuthNamespace {
        plugin_id: crate::PLUGIN_ID.to_owned(),
        credential_namespace: instance.auth.credential_namespace.clone(),
    }
}

/// The host's view of `readiness`.
#[must_use]
pub fn status(instance: &HarnessInstance, readiness: AuthReadiness) -> ManagedAuthStatus {
    ManagedAuthStatus {
        namespace: namespace(instance),
        custody: AuthCustodyMode::NativeManaged,
        readiness,
    }
}

/// `opencode auth login` for the user's terminal, without the server that `OpenCode` shares
/// between its programs.
fn login_plan(
    instance: &HarnessInstance,
    launch: &Launch,
    version: &semver::Version,
    environment: impl Fn(&str) -> Option<String>,
) -> Result<HarnessLoginPlan, OpenCodeError> {
    let text = |path: &std::path::Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or(OpenCodeError::Configuration)
    };
    let mut variables: BTreeMap<String, String> = FORWARDED_ENV
        .into_iter()
        .filter_map(|key| Some((key.to_owned(), environment(key)?)))
        .collect();
    variables.insert("XDG_DATA_HOME".to_owned(), text(&launch.data_home()?)?);
    Ok(HarnessLoginPlan {
        schema_version: HARNESS_SCHEMA_VERSION,
        namespace: namespace(instance),
        method: HarnessLoginMethod {
            method_id: NATIVE_LOGIN_METHOD.to_owned(),
            support: HarnessSupportLevel::Supported,
            custody: AuthCustodyMode::NativeManaged,
            execution: HarnessLoginExecution::ClientTerminal,
            native_inactivity: HarnessNativeLoginState::Unknown,
        },
        executable: instance.executable.clone(),
        expected_version: version.to_string(),
        working_directory: text(&launch.working_directory)?,
        arguments: ["auth", "login", "--standalone"]
            .map(str::to_owned)
            .to_vec(),
        environment: variables,
    })
}

/// Serve `prepare_login`.
///
/// # Errors
/// * Refuses invalid requests, and instances whose `OpenCode` is missing or too old.
pub fn prepare_login(
    request: &HarnessLoginRequest,
    context: &ProductInvocationContext,
) -> author::Result<HarnessLoginReply> {
    if request.validate().is_err() {
        return Err(author::Error::service(
            "invalid_request",
            "Invalid login request identity",
        ));
    }
    let plan = Config::from_context(context).and_then(|config| {
        config.validate_instance(&request.instance)?;
        let launch = config
            .launch(&request.instance, &request.instance.config_namespace)?
            .somewhere();
        let version = launch.supported_version()?;
        login_plan(&request.instance, &launch, &version, |key| {
            std::env::var(key).ok()
        })
    });
    let reply = plan.map(|plan| HarnessLoginReply {
        schema_version: HARNESS_SCHEMA_VERSION,
        request_id: request.request_id.clone(),
        plan,
    });
    reply
        .ok()
        .filter(|reply| reply.validate_for(request).is_ok())
        .ok_or_else(|| {
            author::Error::service("policy", "Native login selection unsupported or mismatched")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::instance;

    #[test]
    fn the_sign_in_runs_in_the_instances_data_directory_and_gets_no_keys() {
        let instance = instance();
        let mut launch = Config::default().launch(&instance, "/").unwrap();
        let version = semver::Version::new(2, 6, 7);
        // Every variable is set: only those that OpenCode may get are passed on.
        let plan = login_plan(&instance, &launch, &version, |_| Some("set".into())).unwrap();
        plan.validate().unwrap();
        assert_eq!(plan.arguments, ["auth", "login", "--standalone"]);
        assert_eq!(plan.environment["XDG_DATA_HOME"], "/home/user/.local/share");
        assert_eq!(plan.environment["HOME"], "set");
        assert!(!plan.environment.keys().any(|key| key.contains("KEY")));

        // A database of Bcode's own has its own sign-in, and is not where an old one lies.
        launch.own_database = true;
        let plan = login_plan(&instance, &launch, &version, |_| None).unwrap();
        assert_eq!(
            plan.environment["XDG_DATA_HOME"],
            "/home/user/.local/share/opencode/bcode"
        );
    }
}
