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

/// Why an authorized account could not be selected.
#[derive(Debug, PartialEq, Eq)]
pub enum SelectionError {
    /// No allowed choice, or a required session pin is missing or revoked.
    Policy,
    /// All allowed choices are temporarily limited.
    Limited,
}

impl SignInPlan {
    /// Select a sign-in before credential lookup. New-session-only routing
    /// requires the original authorized pin on continuation.
    ///
    /// # Errors
    /// Returns [`SelectionError::Policy`] for a blocked selection and
    /// [`SelectionError::Limited`] when all permitted alternatives are resting.
    pub fn choose(
        &self,
        new_session: bool,
        pin: Option<&SignIn>,
        limited: impl Fn(&SignIn) -> bool,
    ) -> Result<&SignIn, SelectionError> {
        let allowed = |account: &&SignIn| !(self.disable_api_credit && account.paid());
        if !self.switching.allows(new_session, false, false) {
            let required = match self.switching {
                Switching::NewSessions => pin,
                _ => self.accounts.first(),
            }
            .ok_or(SelectionError::Policy)?;
            return self
                .accounts
                .iter()
                .find(|item| *item == required)
                .filter(allowed)
                .ok_or(SelectionError::Policy);
        }
        let mut choices = self.accounts.iter().filter(allowed).peekable();
        choices.peek().ok_or(SelectionError::Policy)?;
        choices
            .find(|account| !limited(account))
            .ok_or(SelectionError::Limited)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_and_commit_always_prevent_switching() {
        for mode in [
            Switching::Never,
            Switching::NewSessions,
            Switching::Automatic,
        ] {
            for new in [false, true] {
                assert!(!mode.allows(new, true, false));
                assert!(!mode.allows(new, false, true));
                assert_eq!(
                    mode.allows(new, false, false),
                    mode == Switching::Automatic || (new && mode == Switching::NewSessions)
                );
            }
        }
    }

    #[test]
    fn continuation_honors_policy_and_requires_an_authorized_pin() {
        let primary = SignIn::Subscription("FIRST".into());
        let paid = SignIn::ApiCredit("SECOND".into());
        let mut plan = SignInPlan {
            accounts: vec![primary.clone(), paid.clone()],
            switching: Switching::Automatic,
            disable_api_credit: false,
            return_delay_seconds: 0,
        };
        let limited = |item: &SignIn| *item == primary;
        assert!(plan.choose(false, None, limited).unwrap().paid());
        assert!(matches!(
            plan.choose(true, None, |_| true),
            Err(SelectionError::Limited)
        ));
        plan.switching = Switching::Never;
        assert!(!plan.choose(false, Some(&paid), limited).unwrap().paid());
        plan.switching = Switching::NewSessions;
        assert!(plan.choose(true, None, limited).unwrap().paid());
        assert!(plan.choose(false, Some(&paid), |_| true).unwrap().paid());
        assert!(matches!(
            plan.choose(false, None, limited),
            Err(SelectionError::Policy)
        ));
        plan.disable_api_credit = true;
        assert!(matches!(
            plan.choose(false, Some(&paid), limited),
            Err(SelectionError::Policy)
        ));
        plan.accounts.remove(0);
        assert!(matches!(
            plan.choose(false, Some(&primary), limited),
            Err(SelectionError::Policy)
        ));
        assert!(matches!(
            plan.choose(true, None, limited),
            Err(SelectionError::Policy)
        ));
    }
}
