//! What the user's auth broker can use for Claude Code on machines. Anthropic lets no other software
//! hold a subscription's sign-in, so that is a key.
use crate::ClaudeCodePlugin;
use bcode_broker_models::{
    BrokerOffer, BrokerOfferList, OfferHeader, OfferRefusalList, OfferRefusals, Refusal,
    RefusalEnd, RefusalMeaning, offers::v1, refusals::v1 as refusals_v1,
};
use bmux_plugin_sdk::author::{self, Call};
use std::{
    collections::BTreeMap,
    future::{Future, ready},
};

const NAME: &str = "anthropic";

impl v1::BrokerOffers for ClaudeCodePlugin {
    fn offers(&self, _cx: &Call) -> impl Future<Output = author::Result<BrokerOfferList>> + Send {
        let key = BrokerOffer {
            name: NAME.to_owned(),
            title: "Anthropic API key, for Claude Code".to_owned(),
            used_by: "claude".to_owned(),
            base_url: "https://api.anthropic.com".to_owned(),
            header: OfferHeader::ApiKey,
            routes: Vec::new(),
            sign_in: None,
            note: Some(
                "Create a key at https://console.anthropic.com/settings/keys. A Claude \
                 subscription cannot go through a broker; `bcode machine` gives machines a token \
                 of it instead."
                    .to_owned(),
            ),
        };
        ready(Ok(BrokerOfferList { offers: vec![key] }))
    }
}

impl refusals_v1::BrokerRefusals for ClaudeCodePlugin {
    fn refusals(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<OfferRefusalList>> + Send {
        ready(Ok(OfferRefusalList {
            offers: vec![OfferRefusals {
                offer: NAME.to_owned(),
                refusals: refusals(),
            }],
        }))
    }
}

/// What Anthropic answers when a key's organization cannot pay or the key does not count any more, by
/// <https://platform.claude.com/docs/en/api/errors> and
/// <https://platform.claude.com/docs/en/api/rate-limits#spend-limits>.
///
/// Rate limits (429 with another code or none) and overload (529) pass by themselves, and another
/// organization has no prompt cache of the conversation, so they are not here. Neither is an
/// organization that is on hold for trust and safety: that is for its owner to settle.
fn refusals() -> Vec<Refusal> {
    const TYPE: &str = "error.type";
    const CODE: &str = "error.details.error_code";
    const MESSAGE: &str = "error.message";
    let one = |status, equals: &[(&str, &str)], begins: Option<&str>, meaning, reason: &str| {
        let text = |(at, value): &(&str, &str)| ((*at).to_owned(), (*value).to_owned());
        Refusal {
            status,
            equals: equals.iter().map(text).collect(),
            begins: begins
                .map(|begins| (MESSAGE.to_owned(), begins.to_owned()))
                .into_iter()
                .collect::<BTreeMap<_, _>>(),
            meaning,
            reason: Some(reason.to_owned()),
            ends: None,
        }
    };
    let monthly = |refusal: Refusal| Refusal {
        ends: Some(RefusalEnd::NextMonth),
        ..refusal
    };
    let invalid = (TYPE, "invalid_request_error");
    let (used_up, ended) = (RefusalMeaning::UsedUp, RefusalMeaning::KeyEnded);
    vec![
        one(
            401,
            &[],
            Some("CORS requests are not allowed"),
            RefusalMeaning::Request,
            "the request came from a browser",
        ),
        one(
            401,
            &[],
            None,
            ended,
            "revoked, disabled, expired or no valid key",
        ),
        one(
            402,
            &[(TYPE, "billing_error")],
            None,
            used_up,
            "a problem with its billing",
        ),
        monthly(one(
            429,
            &[(CODE, "enforced_spend_limit_reached")],
            None,
            used_up,
            "the monthly spend cap of its organization is reached",
        )),
        one(
            429,
            &[(CODE, "contract_spend_limit_reached")],
            None,
            used_up,
            "the spend limit of its organization's contract is reached",
        ),
        // These have no code. The documentation names how the messages of a limit begin.
        monthly(one(
            400,
            &[invalid],
            Some("You have reached your specified API usage limits"),
            used_up,
            "the spend limit that its organization set is reached",
        )),
        monthly(one(
            400,
            &[invalid],
            Some("You have reached your specified workspace API usage limits"),
            used_up,
            "the spend limit of its workspace is reached",
        )),
        // Not in the documentation of the API, but what it is seen to answer.
        one(
            400,
            &[invalid],
            Some("Your credit balance is too low"),
            used_up,
            "out of credit",
        ),
        one(
            400,
            &[(CODE, "organization_on_hold")],
            None,
            RefusalMeaning::Request,
            "its organization is on hold",
        ),
        one(
            400,
            &[invalid],
            Some("This organization has been disabled"),
            ended,
            "its organization is disabled",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_auth_broker_plugin::keys::{Choice, Keys};
    use serde_json::{Value, json};

    fn moves(status: u16, error: &Value) -> bool {
        // As the broker's settings take them.
        let refusals = serde_json::to_value(refusals()).expect("json");
        let refusals = serde_json::from_value(refusals).expect("the broker takes them");
        let keys = Keys::new(
            "anthropic".to_owned(),
            Vec::new(),
            Choice {
                refusals,
                ..Choice::default()
            },
        );
        let body = json!({ "type": "error", "error": error, "request_id": "req_1" });
        keys.refused(status, body.to_string().as_bytes()).is_some()
    }

    #[test]
    fn a_key_that_cannot_pay_or_does_not_count_moves_on() {
        let limit = "You have reached your specified API usage limits. You will regain access on \
                     2026-09-01 at 00:00 UTC.";
        for (status, error) in [
            (
                401,
                json!({ "type": "authentication_error", "message": "invalid x-api-key" }),
            ),
            (
                402,
                json!({ "type": "billing_error", "message": "Billing error" }),
            ),
            (
                429,
                json!({ "type": "rate_limit_error", "message": "You have reached your API usage \
                    limits", "details": { "error_code": "enforced_spend_limit_reached" } }),
            ),
            (
                429,
                json!({ "type": "rate_limit_error", "message": "",
                    "details": { "error_code": "contract_spend_limit_reached" } }),
            ),
            (
                400,
                json!({ "type": "invalid_request_error", "message": limit }),
            ),
            (
                400,
                json!({ "type": "invalid_request_error",
                    "message": limit.replace("specified", "specified workspace") }),
            ),
            (
                400,
                json!({ "type": "invalid_request_error", "message": "Your credit balance is too \
                    low to access the Anthropic API." }),
            ),
            (
                400,
                json!({ "type": "invalid_request_error",
                    "message": "This organization has been disabled." }),
            ),
        ] {
            assert!(moves(status, &error), "{status} {error}");
        }
    }

    #[test]
    fn what_passes_or_is_about_the_request_does_not() {
        for (status, error) in [
            (
                429,
                json!({ "type": "rate_limit_error", "message": "Too many requests" }),
            ),
            (
                429,
                json!({ "type": "rate_limit_error", "message": "",
                    "details": { "error_code": "ramp_limit_exceeded" } }),
            ),
            (
                529,
                json!({ "type": "overloaded_error", "message": "Overloaded" }),
            ),
            (
                400,
                json!({ "type": "invalid_request_error", "message": "messages: empty" }),
            ),
            (
                403,
                json!({ "type": "permission_error", "message": "not allowed" }),
            ),
            (
                401,
                json!({ "type": "authentication_error", "message": "CORS requests are not allowed \
                    for this Organization because of its settings" }),
            ),
            (
                400,
                json!({ "type": "invalid_request_error",
                    "message": "This organization has been disabled.",
                    "details": { "error_code": "organization_on_hold" } }),
            ),
        ] {
            assert!(!moves(status, &error), "{status} {error}");
        }
    }
}
