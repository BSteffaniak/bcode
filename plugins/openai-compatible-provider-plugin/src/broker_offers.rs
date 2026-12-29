//! What the user's auth broker can offer Codex on machines.
use crate::OpenAiCompatibleProviderPlugin;
use bcode_broker_models::{
    BrokerOffer, BrokerOfferList, OfferHeader, OfferRefusalList, OfferRefusals, OfferSignIn,
    Refusal, RefusalMeaning, offers::v1, refusals::v1 as refusals_v1,
};
use bmux_plugin_sdk::author::{self, Call};
use std::{
    collections::BTreeMap,
    future::{Future, ready},
};

const API: &str = "https://api.openai.com";
const CODEX: &str = "codex";
/// The offer that is a key.
const KEY: &str = "openai";

fn offers() -> Vec<BrokerOffer> {
    let offer = |name: &str, title: &str, sign_in, note: &str| BrokerOffer {
        name: name.to_owned(),
        title: title.to_owned(),
        used_by: CODEX.to_owned(),
        base_url: API.to_owned(),
        header: OfferHeader::Bearer,
        routes: Vec::new(),
        sign_in,
        note: Some(note.to_owned()),
    };
    let plan = OfferSignIn {
        provider_id: crate::chatgpt_app::PROVIDER.to_owned(),
        owner_plugin_id: "bcode.openai-compatible".to_owned(),
        credential: "access_token".to_owned(),
    };
    vec![
        offer(
            "chatgpt",
            "ChatGPT plan, for Codex",
            Some(plan),
            "OpenAI decides which uses of a plan it permits, so offer it to nobody but yourself.",
        ),
        offer(
            KEY,
            "OpenAI API key, for Codex",
            None,
            "Create a key at https://platform.openai.com/api-keys.",
        ),
    ]
}

impl v1::BrokerOffers for OpenAiCompatibleProviderPlugin {
    fn offers(&self, _cx: &Call) -> impl Future<Output = author::Result<BrokerOfferList>> + Send {
        ready(Ok(BrokerOfferList { offers: offers() }))
    }
}

impl refusals_v1::BrokerRefusals for OpenAiCompatibleProviderPlugin {
    fn refusals(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<OfferRefusalList>> + Send {
        ready(Ok(OfferRefusalList {
            offers: vec![OfferRefusals {
                offer: KEY.to_owned(),
                refusals: refusals(),
            }],
        }))
    }
}

/// What `OpenAI` answers when a key cannot pay, by
/// <https://developers.openai.com/api/docs/guides/error-codes>. A rate limit has the same status and
/// passes by itself. When a limit ends is not documented.
fn refusals() -> Vec<Refusal> {
    let one = |at: &str, value: &str, reason: &str| Refusal {
        status: 429,
        equals: BTreeMap::from([(at.to_owned(), value.to_owned())]),
        begins: BTreeMap::new(),
        meaning: RefusalMeaning::UsedUp,
        reason: Some(reason.to_owned()),
        ends: None,
    };
    let code = |value, reason| one("error.code", value, reason);
    vec![
        code("credit_balance_exhausted", "out of credit"),
        code(
            "organization_spend_limit_exceeded",
            "the monthly spend limit of its organization is reached",
        ),
        code(
            "project_spend_limit_exceeded",
            "the spend limit of its project is reached",
        ),
        code(
            "api_key_spend_limit_exceeded",
            "its own monthly spend limit is reached",
        ),
        code(
            "organization_usage_limit_exceeded",
            "the usage limit of its organization is reached",
        ),
        // The broader type of all these, also with a code that is not known here.
        one("error.type", "insufficient_quota", "out of quota or credit"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rate_limit_is_no_sign_of_a_key_that_is_used_up() {
        let matches = |kind: &str, code: &str| {
            let error = BTreeMap::from([("error.type", kind), ("error.code", code)]);
            refusals().iter().any(|refusal| {
                refusal.status == 429
                    && (refusal.equals.iter()).all(|(at, value)| error[at.as_str()] == value)
            })
        };
        assert!(matches("insufficient_quota", "insufficient_quota"));
        assert!(matches("billing_error", "credit_balance_exhausted"));
        assert!(!matches("rate_limit_error", "slow_down"));
        assert!(!matches("requests", "rate_limit_exceeded"));
    }

    /// The broker signs in with what the plugin itself contributes.
    #[test]
    fn a_sign_in_on_offer_is_one_of_this_plugin() {
        let contributions = crate::auth_provider_contributions();
        for sign_in in offers().into_iter().filter_map(|offer| offer.sign_in) {
            let provider = (contributions.iter())
                .find(|provider| provider.provider_id == sign_in.provider_id)
                .expect("a provider of this plugin");
            assert!(provider.methods.iter().any(|method| {
                let bcode_provider_auth_models::AuthMethodContribution::Interactive {
                    credentials,
                    ..
                } = method
                else {
                    return false;
                };
                (credentials.iter()).any(|one| one.credential_id == sign_in.credential)
            }));
        }
    }
}
