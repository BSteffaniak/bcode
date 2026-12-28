//! What the user's auth broker can offer Codex on machines.
use crate::OpenAiCompatibleProviderPlugin;
use bcode_broker_models::{BrokerOffer, BrokerOfferList, OfferHeader, OfferSignIn, offers::v1};
use bmux_plugin_sdk::author::{self, Call};
use std::future::{Future, ready};

const API: &str = "https://api.openai.com";
const CODEX: &str = "codex";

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
            "openai",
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

#[cfg(test)]
mod tests {
    use super::*;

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
