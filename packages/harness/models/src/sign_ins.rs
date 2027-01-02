//! The sign-ins that a harness can use, and a turn that ended because one cannot be used any more.
//!
//! An adapter reports such an end as a vendor observation, like a usage limit
//! ([`crate::HarnessUsageLimit`]). Unlike a limit it does not pass by itself.

use crate::{
    HarnessContractError, HarnessObservationKind, HarnessSignIn, HarnessUseSignInRequest,
    MAX_HARNESS_ITEMS, NATIVE_SIGN_IN_ENDED_NAMESPACE, id, text,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;

/// The name of the sign-in that a harness keeps itself.
pub const OWN_SIGN_IN: &str = "own";
/// The code of the diagnostic with which a harness tells in the conversation what the host says about
/// the sign-in of a process.
pub const SIGN_IN_NOTE_CODE: &str = "native_sign_in";
/// Sign-ins of one instance, at most.
pub const MAX_HARNESS_SIGN_INS: usize = MAX_HARNESS_ITEMS;

/// Why a sign-in cannot be used any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessSignInEnd {
    /// No credit is left, or it cannot be paid.
    NoCredit,
    /// A spending limit of the organization or the workspace is reached.
    SpendingLimit,
    /// The service refuses it, as when it was revoked.
    Refused,
}

impl HarnessSignInEnd {
    /// The observation that reports this end.
    #[must_use]
    pub fn observation(self) -> HarnessObservationKind {
        HarnessObservationKind::Vendor {
            namespace: NATIVE_SIGN_IN_ENDED_NAMESPACE.into(),
            detail: json!({ "reason": self }),
        }
    }

    /// The end that `kind` reports, if it reports one.
    #[must_use]
    pub fn from_observation(kind: &HarnessObservationKind) -> Option<Self> {
        let HarnessObservationKind::Vendor { namespace, detail } = kind else {
            return None;
        };
        if namespace != NATIVE_SIGN_IN_ENDED_NAMESPACE {
            return None;
        }
        Self::deserialize(detail.get("reason")?).ok()
    }
}

/// Check what a plugin lists.
///
/// # Errors
/// Rejects too many sign-ins, malformed text and names that are not unique.
pub fn validate_sign_ins(sign_ins: &[HarnessSignIn]) -> Result<(), HarnessContractError> {
    if sign_ins.len() > MAX_HARNESS_SIGN_INS {
        return Err(HarnessContractError::BoundsExceeded);
    }
    let mut names = BTreeSet::new();
    for sign_in in sign_ins {
        id(&sign_in.name)?;
        id(&sign_in.title)?;
        if !names.insert(&sign_in.name) {
            return Err(HarnessContractError::InvalidShape);
        }
    }
    Ok(())
}

impl HarnessUseSignInRequest {
    /// Check the request before it is acted on.
    ///
    /// # Errors
    /// Rejects malformed identities, generation zero and excessive text.
    pub fn validate(&self) -> Result<(), HarnessContractError> {
        self.instance.validate()?;
        id(&self.session_id)?;
        id(&self.name)?;
        if self.generation == 0 {
            return Err(HarnessContractError::InvalidShape);
        }
        if let Some(kept) = &self.kept {
            id(&kept.method)?;
            text(&kept.credential_namespace)?;
        }
        self.note.as_deref().map_or(Ok(()), text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_end_survives_its_observation_and_others_are_not_taken() {
        for end in [
            HarnessSignInEnd::NoCredit,
            HarnessSignInEnd::SpendingLimit,
            HarnessSignInEnd::Refused,
        ] {
            assert_eq!(
                HarnessSignInEnd::from_observation(&end.observation()),
                Some(end)
            );
        }
        let limit = crate::HarnessUsageLimit::default().observation();
        assert_eq!(HarnessSignInEnd::from_observation(&limit), None);
    }

    #[test]
    fn listed_names_are_unique() {
        let own = HarnessSignIn {
            name: OWN_SIGN_IN.into(),
            title: "Subscription".into(),
            costs: false,
        };
        assert!(validate_sign_ins(std::slice::from_ref(&own)).is_ok());
        assert!(validate_sign_ins(&[own.clone(), own]).is_err());
    }
}
