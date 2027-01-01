//! Credential-free policy for choosing among operator-authorized sign-ins.
//! Providers retain custody, interpret limits and decide which boundaries are safe.

use serde::Deserialize;

/// When an alternative may be used. A running native process must still be
/// reopened by the host before its environment can change.
#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Switching {
    /// Keep the first choice.
    Never,
    /// Only choose alternatives when starting new sessions.
    NewSessions,
    /// Also allow a switch on a safe continuation.
    #[default]
    Automatic,
}

impl Switching {
    /// Whether a switch is allowed at this boundary. A committed request cannot
    /// be replayed even when automatic switching is enabled.
    #[must_use]
    pub const fn allows(self, new_session: bool, cancelled: bool, committed: bool) -> bool {
        !cancelled
            && !committed
            && match self {
                Self::Never => false,
                Self::NewSessions => new_session,
                Self::Automatic => true,
            }
    }
}

/// An operator-provided public label, never credential material.
#[derive(Clone, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum SignIn {
    /// A subscription token.
    Subscription(String),
    /// Explicit authorization to use billed API credit.
    ApiCredit(String),
}

impl SignIn {
    /// Public account name.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Subscription(name) | Self::ApiCredit(name) => name,
        }
    }

    /// Whether this selection spends API credit.
    #[must_use]
    pub const fn paid(&self) -> bool {
        matches!(self, Self::ApiCredit(_))
    }
}

/// Ordered choices for a single service. The first entry can also be an
/// explicitly selected API account.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignInPlan {
    /// In preference order, with subscriptions before fallback keys.
    pub accounts: Vec<SignIn>,
    /// Scope of automatic changes.
    #[serde(default)]
    pub switching: Switching,
    /// Forbid any API key, including an explicitly listed primary.
    #[serde(default)]
    pub disable_api_credit: bool,
    /// Extra time to wait after a reset before preferring that account again.
    #[serde(default)]
    pub return_delay_seconds: u32,
}

impl SignInPlan {
    /// Choose the first eligible account. Missing credentials must be handled
    /// separately and must never be treated as evidence of exhaustion.
    pub fn choose(&self, new_session: bool, limited: impl Fn(&SignIn) -> bool) -> Option<&SignIn> {
        self.accounts
            .iter()
            .enumerate()
            .find_map(|(index, account)| {
                if self.disable_api_credit && account.paid() {
                    return None;
                }
                if !self.switching.allows(new_session, false, false) {
                    return (index == 0).then_some(account);
                }
                (!limited(account)).then_some(account)
            })
    }
}
