//! How machines can use the keys of these providers.
use crate::{OpenAiCompatibleProviderPlugin, auth_provider_contributions};
use bcode_machine_models::agent::{
    self, AgentDescription, FoundSignIns, PackRequest, PackedSettings, PackedSignIn,
    SettingsRequest,
};
use bcode_provider_auth::machine_sign_ins::ProviderSignIns;
use bmux_plugin_sdk::author::{self, Call};
use std::future::{Future, ready};

/// This plugin.
const PLUGIN: &str = "bcode.openai-compatible";

fn failed(error: String) -> author::Error {
    author::Error::service("sign_in_failed", error)
}

impl agent::v1::AgentSignIn for OpenAiCompatibleProviderPlugin {
    fn describe(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<AgentDescription>> + Send {
        ready(Ok(AgentDescription {
            programs: Vec::new(),
        }))
    }

    fn find(&self, _cx: &Call) -> impl Future<Output = author::Result<FoundSignIns>> + Send {
        let sign_ins = ProviderSignIns {
            plugin_id: PLUGIN,
            providers: &auth_provider_contributions(),
        };
        ready(sign_ins.find().map_err(failed))
    }

    fn pack(
        &self,
        _cx: &Call,
        request: PackRequest,
    ) -> impl Future<Output = author::Result<PackedSignIn>> + Send {
        let sign_ins = ProviderSignIns {
            plugin_id: PLUGIN,
            providers: &auth_provider_contributions(),
        };
        ready(sign_ins.pack(&request).map_err(failed))
    }

    /// Settings of agents are those of programs. Bcode's own come with the setup of a machine.
    fn settings(
        &self,
        _cx: &Call,
        _request: SettingsRequest,
    ) -> impl Future<Output = author::Result<PackedSettings>> + Send {
        ready(Ok(PackedSettings { packed: None }))
    }
}
