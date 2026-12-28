//! What the user's auth broker can use for Claude Code on machines. Anthropic lets no other software
//! hold a subscription's sign-in, so that is a key.
use crate::ClaudeCodePlugin;
use bcode_broker_models::{BrokerOffer, BrokerOfferList, OfferHeader, offers::v1};
use bmux_plugin_sdk::author::{self, Call};
use std::future::{Future, ready};

impl v1::BrokerOffers for ClaudeCodePlugin {
    fn offers(&self, _cx: &Call) -> impl Future<Output = author::Result<BrokerOfferList>> + Send {
        let key = BrokerOffer {
            name: "anthropic".to_owned(),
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
