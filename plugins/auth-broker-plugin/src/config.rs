//! Validation of the non-secret single-owner broker configuration.
use std::net::SocketAddr;

use crate::ServeRequest;

impl ServeRequest {
    /// The socket address to bind, when `bind` is one.
    #[must_use]
    pub fn bind_address(&self) -> Option<SocketAddr> {
        self.bind.parse().ok()
    }

    /// Validate before binding or making any network requests.
    ///
    /// # Errors
    /// Rejects blank/broad policy, invalid limits, and unprotected public listeners. Also rejects a
    /// `bind` that is not a socket address, and a configuration with neither allowed workflows nor
    /// a relay. The relay's own settings are checked when it is built.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(1..=900).contains(&self.lease_seconds) {
            return Err("broker lease_seconds must be between 1 and 900; renewal is unsupported");
        }
        let serves_workflows = !self.allow.is_empty();
        if self.invocation_id.is_empty() || self.invocation_id.len() > 128 {
            return Err("invalid broker invocation_id: it must have 1 to 128 bytes");
        }
        if !serves_workflows && self.relay.is_none() {
            return Err("the broker has nothing to serve: configure allow or relay");
        }
        if serves_workflows && self.audience.is_empty() {
            return Err("broker audience is missing; workflows in allow need it");
        }
        if self.audience.len() > 256 {
            return Err("broker audience must not exceed 256 bytes");
        }
        if self.allow.len() > 64 {
            return Err("broker allow must not have more than 64 workflows");
        }
        if !(1..=4096).contains(&self.max_leases) {
            return Err("broker max_leases must be between 1 and 4096");
        }
        let Some(bind) = self.bind_address() else {
            return Err("broker bind must be a socket address, such as 127.0.0.1:8080");
        };
        if !bind.ip().is_loopback() && !self.trusted_tls_ingress {
            return Err(
                "broker bind is not a loopback address; that needs trusted_tls_ingress = true",
            );
        }
        for rule in &self.allow {
            if rule.repository_id.is_empty()
                || !rule.repository_id.bytes().all(|byte| byte.is_ascii_digit())
                || !rule.repository.contains('/')
                || !rule.workflow_ref.contains("/.github/workflows/")
                || !rule.workflow_ref.contains('@')
                || !rule.git_ref.starts_with("refs/")
                || !rule.subject.starts_with("repo:")
                || [
                    &rule.repository,
                    &rule.workflow_ref,
                    &rule.git_ref,
                    &rule.subject,
                ]
                .iter()
                .any(|value| {
                    value.len() > 1024 || value.contains('*') || value.trim() != value.as_str()
                })
                || rule.job_workflow_ref.as_ref().is_some_and(|value| {
                    value.is_empty() || value.len() > 1024 || value.contains('*')
                })
            {
                return Err("invalid exact workflow allowlist");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configuration() -> serde_json::Value {
        serde_json::json!({
            "invocation_id":"serve", "bind":"127.0.0.1:8080", "trusted_tls_ingress":false,
            "audience":"https://broker.example/actions", "max_leases":1,
            "allow":[{"repository_id":"1", "repository":"owner/repo",
                "workflow_ref":"owner/repo/.github/workflows/agent.yml@refs/heads/main",
                "git_ref":"refs/heads/main", "subject":"repo:owner/repo:ref:refs/heads/main"}]
        })
    }

    #[test]
    fn the_relay_and_the_model_gateway_are_each_optional_but_not_both() {
        let valid = |value: &serde_json::Value| {
            serde_json::from_value::<ServeRequest>(value.clone())
                .expect("request")
                .validate()
                .is_ok()
        };
        let mut value = configuration();
        value["audience"] = "".into();
        assert!(!valid(&value), "workflows need an audience");
        value["allow"] = serde_json::json!([]);
        assert!(!valid(&value), "nothing to serve");
        value["relay"] = serde_json::json!({
            "origin": "https://broker.example",
            "owners": [], "credentials": [], "registry_file": "/data/machines.json"
        });
        assert!(valid(&value));
    }

    #[test]
    fn a_refusal_names_the_setting() {
        for (setting, wrong) in [
            ("invocation_id", serde_json::json!("")),
            ("audience", "".into()),
            ("audience", "a".repeat(257).into()),
            ("allow", serde_json::json!([])),
            ("max_leases", 0.into()),
            ("bind", "localhost".into()),
            ("trusted_tls_ingress", false.into()),
        ] {
            let mut value = configuration();
            if setting == "trusted_tls_ingress" {
                value["bind"] = "0.0.0.0:8080".into();
            }
            value[setting] = wrong;
            let error = serde_json::from_value::<ServeRequest>(value)
                .expect("request")
                .validate()
                .expect_err(setting);
            assert!(error.contains(setting), "{setting}: {error}");
        }
    }

    #[test]
    fn lease_default_and_hard_limit_are_explicit() {
        let mut value = configuration();
        let config: ServeRequest = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(config.lease_seconds, 900);
        assert!(config.validate().is_ok());
        for seconds in [0, 901, 86400] {
            value["lease_seconds"] = seconds.into();
            let config: ServeRequest = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(
                config.validate(),
                Err("broker lease_seconds must be between 1 and 900; renewal is unsupported")
            );
        }
        value["lease_seconds"] = 900.into();
        assert!(
            serde_json::from_value::<ServeRequest>(value)
                .unwrap()
                .validate()
                .is_ok()
        );
    }
}
