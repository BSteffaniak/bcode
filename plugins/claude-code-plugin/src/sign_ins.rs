//! Operator-only native launch choices. Never read account names or environment
//! variable references from a task, repository, or native observation.

use crate::config::{ApiBilling, InstanceConfig, InvocationCredential};
use bcode_claude_code::{BillingRoute, LaunchOptions, NativeEnvironment, SettingsInheritance};
use bcode_harness_models::{
    HarnessFailure, HarnessInstance, HarnessObservationKind, HarnessUsageLimit,
};
use bcode_model_provider_runtime::sign_ins::{SelectionError, SignIn, SignInPlan, Switching};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    instance: String,
    executable: String,
    config_namespace: String,
    profile: String,
    plan: SignInPlan,
}

fn bound_plan(raw: &str, instance: &HarnessInstance) -> Result<Option<SignInPlan>, HarnessFailure> {
    let bindings: Vec<Binding> = serde_json::from_str(raw).map_err(|_| HarnessFailure::Policy)?;
    let mut matching = bindings
        .into_iter()
        .filter(|item| item.instance == instance.instance_id);
    let Some(binding) = matching.next() else {
        return Ok(None);
    };
    if matching.next().is_some()
        || binding.executable != instance.executable
        || binding.config_namespace != instance.config_namespace
        || binding.profile != instance.auth.profile
    {
        return Err(HarnessFailure::Policy);
    }
    Ok(Some(binding.plan))
}

#[derive(Default)]
struct Health {
    until: BTreeMap<SignIn, u64>,
    // Missing pins (including after restart) never authorize a change on resume.
    pins: VecDeque<((String, String), SignIn)>,
}

/// Machine-local cooldowns and session choices shared by the plugin runtime.
#[derive(Default)]
pub struct Accounts(Arc<Mutex<Health>>);

/// The non-secret choice retained by one native process.
pub struct Selection {
    accounts: Arc<Mutex<Health>>,
    account: SignIn,
    reason: &'static str,
    pending_pin: Option<(String, String)>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Selection {
    /// Commit only after a successful open, never for a probe.
    pub(super) fn commit(&mut self) -> Result<(), HarnessFailure> {
        if let Some(key) = self.pending_pin.take() {
            let mut health = self
                .accounts
                .lock()
                .map_err(|_| HarnessFailure::Unavailable)?;
            health.pins.retain(|(old, _)| *old != key);
            if health.pins.len() >= 4096 {
                health.pins.pop_front();
            }
            health.pins.push_back((key, self.account.clone()));
        }
        Ok(())
    }

    pub(super) fn notice(&self) -> HarnessObservationKind {
        let billing = if self.account.paid() {
            "paid API credit"
        } else {
            "subscription"
        };
        HarnessObservationKind::Diagnostic {
            code: "claude_sign_in".into(),
            message: format!(
                "Claude Code selected {} ({billing}) — {}.",
                self.account.name(),
                self.reason
            ),
        }
    }

    pub(super) fn limited(&self, limit: &HarnessUsageLimit) {
        self.record(now(), limit);
    }

    fn record(&self, at: u64, limit: &HarnessUsageLimit) {
        let reset = limit
            .resets_at_ms
            .map(|ms| ms.div_ceil(1000))
            .filter(|reset| *reset > at && *reset - at <= 35 * 86_400)
            .unwrap_or_else(|| at.saturating_add(300));
        if let Ok(mut health) = self.accounts.lock() {
            let until = health.until.entry(self.account.clone()).or_default();
            *until = (*until).max(reset);
        }
    }
}

impl Accounts {
    pub(super) fn plan(
        selected: &InstanceConfig,
        instance: &HarnessInstance,
    ) -> Result<Option<SignInPlan>, HarnessFailure> {
        if !matches!(selected.billing, ApiBilling::Native { environment: true }) {
            return Ok(None);
        }
        Self::environment_plan(instance)
    }

    /// The plan that the environment of this process has for `instance`.
    pub(super) fn environment_plan(
        instance: &HarnessInstance,
    ) -> Result<Option<SignInPlan>, HarnessFailure> {
        let Some(raw) = std::env::var_os("BCODE_CLAUDE_SIGN_INS") else {
            return Ok(None);
        };
        let raw = raw
            .to_str()
            .filter(|raw| raw.len() <= 65_536)
            .ok_or(HarnessFailure::Policy)?;
        bound_plan(raw, instance)
    }

    pub(super) fn probe(
        &self,
        selected: &InstanceConfig,
        instance: &HarnessInstance,
        credential: &InvocationCredential,
    ) -> Result<LaunchOptions, HarnessFailure> {
        credential.check_cancelled()?;
        let mut options = selected.options_with_context(
            instance,
            selected.config_directory.clone(),
            None,
            credential,
        )?;
        self.launch(selected, instance, None, &mut options)?;
        credential.check_cancelled()?;
        Ok(options)
    }

    pub(super) fn open(
        &self,
        selected: &InstanceConfig,
        instance: &HarnessInstance,
        open: &crate::HarnessOpenRequest,
        credential: &InvocationCredential,
    ) -> Result<(LaunchOptions, Option<Selection>), HarnessFailure> {
        let mut options = selected.open_options(instance, open, credential)?;
        let account = self.launch(selected, instance, Some(&open.session_id), &mut options)?;
        Ok((options, account))
    }

    fn launch(
        &self,
        selected: &InstanceConfig,
        instance: &HarnessInstance,
        session: Option<&str>,
        options: &mut LaunchOptions,
    ) -> Result<Option<Selection>, HarnessFailure> {
        let Some(plan) = Self::plan(selected, instance)? else {
            return Ok(None);
        };
        self.select(
            &plan,
            (&instance.instance_id, session),
            options,
            now(),
            |key| std::env::var(key).ok(),
        )
        .map(Some)
    }

    fn select(
        &self,
        plan: &SignInPlan,
        (instance, session): (&str, Option<&str>),
        options: &mut LaunchOptions,
        at: u64,
        read: impl FnOnce(&str) -> Option<String>,
    ) -> Result<Selection, HarnessFailure> {
        let mut names = BTreeSet::new();
        if plan.accounts.is_empty()
            || plan.accounts.len() > 32
            || plan.accounts.iter().any(|account| {
                let name = account.name();
                name.is_empty()
                    || name.len() > 48
                    || !name
                        .bytes()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
                    || !names.insert(name)
            })
        {
            return Err(HarnessFailure::Policy);
        }
        let health = self.0.lock().map_err(|_| HarnessFailure::Unavailable)?;
        let pinned = plan.switching == Switching::NewSessions;
        let resume = options.resume_session_id.is_some();
        let pin = if pinned && resume {
            health
                .pins
                .iter()
                .find(|((owner, id), _)| owner == instance && Some(id.as_str()) == session)
                .map(|(_, account)| account)
        } else {
            None
        };
        let account = plan
            .choose(!resume, pin, |item| {
                health.until.get(item).is_some_and(|reset| {
                    reset.saturating_add(u64::from(plan.return_delay_seconds)) > at
                })
            })
            .map_err(|error| match error {
                SelectionError::Policy => HarnessFailure::Policy,
                SelectionError::Limited => HarnessFailure::Unavailable,
            })?;
        drop(health);
        let (source, destination) = match account {
            SignIn::Subscription(_) => ("SUBSCRIPTION", "CLAUDE_CODE_OAUTH_TOKEN"),
            SignIn::ApiCredit(_) => ("API_CREDIT", "ANTHROPIC_API_KEY"),
        };
        let secret = read(&format!("BCODE_CLAUDE_{source}_{}", account.name()))
            .filter(|value| !value.is_empty() && !value.contains(char::is_whitespace))
            .ok_or(HarnessFailure::Authentication)?;
        // Inherited settings can supply a higher-priority key or change its destination.
        options.settings = SettingsInheritance::ExplicitSources;
        options.setting_sources.clear();
        options.environment = NativeEnvironment(crate::environment::launch(false));
        options.environment.0.insert(destination.into(), secret);
        options.billing_route = if account.paid() {
            BillingRoute::ApiKey
        } else {
            BillingRoute::SubscriptionToken
        };
        Ok(Selection {
            accounts: Arc::clone(&self.0),
            account: account.clone(),
            pending_pin: session
                .filter(|_| pinned && !resume)
                .map(|id| (instance.to_owned(), id.to_owned())),
            reason: if pinned && resume {
                "kept for this session"
            } else if account == &plan.accounts[0] {
                "first choice"
            } else {
                "earlier choices limited or disabled"
            },
        })
    }
}

#[cfg(test)]
#[path = "sign_in_tests.rs"]
mod tests;
