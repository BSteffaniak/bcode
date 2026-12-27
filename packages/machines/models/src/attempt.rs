//! What the providers of `machine-attempts/v1` have in common.
use crate::{AttemptResult, Machine, Refusal};

/// How long after `create_before` a machine may usually still appear, in seconds: a request that
/// was sent just before is on its way, and services show what is new a little late.
pub const LATE_SECONDS: u64 = 300;

/// Why no machine was made.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refused {
    /// There is no place now. Later it may work.
    Full,
    /// A limit of the account.
    Limit,
    /// The service does not work now.
    Down,
    /// This machine cannot be made there.
    Impossible,
    /// There is no machine of this attempt.
    None,
    /// An attempt could not be recognised here, but `create` works.
    Unsupported,
}

impl Refused {
    /// The word in the contract.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Limit => "limit",
            Self::Down => "down",
            Self::Impossible => "impossible",
            Self::None => "none",
            Self::Unsupported => "unsupported",
        }
    }

    /// The reason that a word stands for. One that is not known counts as impossible.
    #[must_use]
    pub fn of(word: &str) -> Self {
        [
            Self::Full,
            Self::Limit,
            Self::Down,
            Self::None,
            Self::Unsupported,
        ]
        .into_iter()
        .find(|reason| reason.id() == word)
        .unwrap_or(Self::Impossible)
    }
}

/// Whether an attempt may be called that. So little fits into the labels and names of services.
#[must_use]
pub fn is_attempt(name: &str) -> bool {
    name.len() <= 32
        && name.starts_with(|first: char| first.is_ascii_lowercase())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
}

impl AttemptResult {
    /// There is a machine.
    #[must_use]
    pub const fn made(machine: Machine) -> Self {
        Self {
            made: Some(machine),
            refused: None,
            unclear_until: None,
        }
    }

    /// There is no machine.
    #[must_use]
    pub fn refused(reason: Refused, message: impl Into<String>) -> Self {
        Self {
            made: None,
            refused: Some(Refusal {
                reason: reason.id().to_owned(),
                message: message.into(),
                retry_after_seconds: None,
            }),
            unclear_until: None,
        }
    }

    /// Nothing of the attempt is to be seen `now`. That is certain only a while after the time
    /// until which it may be made.
    #[must_use]
    pub fn not_found(create_before: u64, now: u64) -> Self {
        let certain = create_before.saturating_add(LATE_SECONDS);
        if now >= certain {
            return Self::refused(Refused::None, "no machine was made");
        }
        Self {
            made: None,
            refused: None,
            unclear_until: Some(certain),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_found_is_certain_only_after_a_while() {
        let early = AttemptResult::not_found(1000, 1299);
        assert_eq!((early.refused, early.unclear_until), (None, Some(1300)));
        let late = AttemptResult::not_found(1000, 1300);
        assert_eq!(late.refused.expect("certain").reason, "none");
        assert_eq!(late.unclear_until, None);
        let never = AttemptResult::not_found(u64::MAX, 1300);
        assert_eq!(never.unclear_until, Some(u64::MAX));
    }

    #[test]
    fn a_reason_that_is_not_known_counts_as_impossible() {
        for reason in [Refused::Full, Refused::None, Refused::Impossible] {
            assert_eq!(Refused::of(reason.id()), reason);
        }
        assert_eq!(Refused::of("moonphase"), Refused::Impossible);
    }

    #[test]
    fn an_attempt_has_a_name_that_every_service_can_keep() {
        assert!(is_attempt("a"));
        assert!(is_attempt(&"a1".repeat(16)));
        for name in ["", "A", "1a", "a-b", "a b", "ä", "a\n", &"a".repeat(33)] {
            assert!(!is_attempt(name), "{name}");
        }
    }
}
