#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Plugin-owned entry point for shallow, local session observation.

use std::collections::BTreeSet;

use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandList, CommandOwner, CommandSurface,
    InvokeCommandRequest, InvokeCommandResponse, SlashCommandContribution,
};
use bcode_plugin_sdk::activation::{self, ActivationContributions};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};

const PLUGIN_ID: &str = "bcode.xray";
const OPEN: &str = "xray.open";

/// Contributes Open X-ray without owning the host or any session execution.
#[derive(Default)]
pub struct XrayPlugin;

impl Plugin for XrayPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_command::contract::v1::Commands>()
            .extend::<activation::point::Point>();
    }
}

impl activation::point::Behavior for XrayPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<ActivationContributions>> + Send {
        std::future::ready(activation::contributions(&[open_command()], &[]))
    }
}

/// X-ray's command contract: its command is contributed, not listed.
impl bcode_command::contract::v1::Commands for XrayPlugin {
    fn list(&self, _cx: &Call) -> impl Future<Output = author::Result<CommandList>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_operation",
            "X-ray contributes its command instead of listing it",
        )))
    }

    fn invoke(
        &self,
        _cx: &Call,
        request: InvokeCommandRequest,
    ) -> impl Future<Output = author::Result<InvokeCommandResponse>> + Send {
        std::future::ready(Ok(invoke(&request)))
    }
}

fn open_command() -> CommandContribution {
    CommandContribution {
        id: OPEN.to_owned(),
        title: "Open X-ray".to_owned(),
        description: Some("Open shallow, local observation of this session".to_owned()),
        category: Some("session".to_owned()),
        surfaces: BTreeSet::from([CommandSurface::Palette, CommandSurface::Slash]),
        owner: CommandOwner::Plugin {
            plugin_id: PLUGIN_ID.to_owned(),
        },
        action: CommandAction::Plugin {
            plugin_id: PLUGIN_ID.to_owned(),
            command_id: OPEN.to_owned(),
        },
        slash: Some(SlashCommandContribution {
            name: "xray".to_owned(),
            aliases: BTreeSet::new(),
        }),
        arguments: Vec::new(),
        session: bcode_command::CommandSessionRequirement::Required,
        execution: bcode_command::CommandExecution::Normal,
        caller_execution: false,
        // Only opens an X-ray view of the session; never reads or writes the workspace.
        workspace: bcode_command::CommandWorkspaceRequirement::None,
    }
}

fn invoke(request: &InvokeCommandRequest) -> InvokeCommandResponse {
    let session_id = request
        .context
        .as_ref()
        .and_then(|context| context.session_id);
    let (success, message, effects) = if request.command_id != OPEN {
        (false, "Unknown X-ray command", Vec::new())
    } else if !request.args.is_empty() {
        (
            false,
            "X-ray uses the current session; arguments are not accepted",
            Vec::new(),
        )
    } else if let Some(session_id) = session_id {
        (
            true,
            "Opening X-ray",
            vec![CommandEffect::OpenXray { session_id }],
        )
    } else {
        (false, "Open a session before opening X-ray", Vec::new())
    };
    InvokeCommandResponse {
        success,
        message: Some(message.to_owned()),
        updated_model: None,
        updated_provider: None,
        updated_thinking: None,
        effects,
    }
}

bcode_plugin_sdk::declared_plugin!(
    XrayPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [(
        bcode_command::contract::SERVICE_DESCRIPTOR,
        bcode_command::bpdl::SERVICE_PACKAGES
    )],
);

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_command::CommandInvocationContext;

    fn request() -> InvokeCommandRequest {
        InvokeCommandRequest {
            command_id: OPEN.to_owned(),
            args: std::collections::BTreeMap::new(),
            context: Some(CommandInvocationContext {
                session_id: Some("00000000-0000-0000-0000-000000000001".parse().unwrap()),
                working_directory: "/not-a-target".into(),
                caller_execution: None,
            }),
        }
    }

    #[test]
    fn exact_typed_current_session_is_the_only_target() {
        let request = request();
        let response = invoke(&request);
        assert!(response.success);
        assert_eq!(
            response.effects,
            vec![CommandEffect::OpenXray {
                session_id: request.context.unwrap().session_id.unwrap(),
            }]
        );
        assert!(response.updated_model.is_none());
        assert!(response.updated_provider.is_none());
        let encoded = serde_json::to_vec(&response).unwrap();
        let decoded: InvokeCommandResponse = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.effects, response.effects);
    }

    #[test]
    fn no_ambient_or_argument_target_fallback() {
        let mut request = request();
        request.context = None;
        assert!(!invoke(&request).success);
        assert_eq!(invoke(&request).effects, [] as [CommandEffect; 0]);
        request.context = Some(CommandInvocationContext {
            session_id: None,
            working_directory: "/not-a-target".into(),
            caller_execution: None,
        });
        assert!(!invoke(&request).success);
        request = self::request();
        request
            .args
            .insert("session_id".to_owned(), "other".to_owned());
        assert!(!invoke(&request).success);
        assert_eq!(invoke(&request).effects, [] as [CommandEffect; 0]);
        request.args.clear();
        request.command_id = "other".to_owned();
        assert!(!invoke(&request).success);
    }

    #[test]
    fn the_command_provider_returns_the_typed_effect() {
        use bcode_command::contract::v1::Commands as _;
        let request = request();
        let response =
            futures::executor::block_on(XrayPlugin.invoke(&Call::detached(), request.clone()))
                .unwrap();
        assert_eq!(response, invoke(&request));
    }

    #[test]
    fn the_command_is_contributed_at_activation() {
        use activation::point::Behavior as _;
        let contributions =
            futures::executor::block_on(XrayPlugin.contributions(&Call::detached())).unwrap();
        assert_eq!(
            contributions.commands,
            [serde_json::to_value(open_command()).unwrap()]
        );
        assert_eq!(contributions.auth_providers, [] as [serde_json::Value; 0]);
        let definition = plugin_definition();
        let declaration = definition.metadata.manifest_toml.unwrap();
        assert!(declaration.contains(bcode_plugin_models::activation::EXTENSION_POINT));
    }

    #[test]
    fn palette_and_slash_share_the_plugin_route() {
        let command = open_command();
        assert!(command.surfaces.contains(&CommandSurface::Palette));
        assert!(command.surfaces.contains(&CommandSurface::Slash));
        let slash = command.slash.unwrap();
        assert_eq!(slash.name, "xray");
        assert_eq!(slash.aliases, BTreeSet::new());
        assert_eq!(
            command.session,
            bcode_command::CommandSessionRequirement::Required
        );
        assert_eq!(
            command.action,
            CommandAction::Plugin {
                plugin_id: PLUGIN_ID.to_owned(),
                command_id: OPEN.to_owned()
            }
        );
        assert_eq!(
            command.owner,
            CommandOwner::Plugin {
                plugin_id: PLUGIN_ID.to_owned()
            }
        );
    }
}
