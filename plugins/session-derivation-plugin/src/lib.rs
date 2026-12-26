#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! Plugin-owned fork and clone product workflows over generic session derivation.

pub mod categorization;

use bcode_command::contract::v1::Commands;
use bcode_command::{
    CommandAction, CommandContribution, CommandEffect, CommandExecution, CommandList, CommandOwner,
    CommandSessionRequirement, CommandSurface, InvokeCommandRequest, InvokeCommandResponse,
    SessionOpenFocus, SlashCommandContribution,
};
use bcode_model_provider_runtime::RetainedRuntime;
use bcode_plugin_sdk::activation::{self, ActivationContributions};
use bcode_plugin_sdk::categorization::contract as categories;
use bcode_plugin_sdk::session_derivation::contract::{self as derivation, client};
use bcode_plugin_sdk::{
    NativeServiceContext, ServiceBridgeRequest, ServiceBridgeResponse, ServiceEventEmitter,
    TypedServiceEndpoint,
};
use bcode_session_models::{SESSION_DERIVATION_CONTRACT_VERSION, SessionDerivationOperationId};
use bcode_tool::{ToolInvocationServiceRequest, ToolInvocationServiceResolution};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_tui::event::Event;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::style::{Modifier, Style};
use bmux_tui::text::{Line, Span};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::Duration;

const PLUGIN_ID: &str = "bcode.session-derivation";
const FORK_COMMAND_ID: &str = "session-derivation.fork";
const CLONE_COMMAND_ID: &str = "session-derivation.clone";
const COPY_SESSION_ID_COMMAND_ID: &str = "session-derivation.copy-session-id";

/// Fork, clone and copy-id commands, and session categorization.
#[derive(Default)]
pub struct SessionDerivationPlugin {
    runtime: RetainedRuntime,
}

impl SessionDerivationPlugin {
    /// Run `work`, which waits for the host's answers, on the plugin's own runtime, so that the
    /// host's executor stays free to produce them.
    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> author::Result<T> {
        let unavailable =
            |_| author::Error::service("unavailable", "session derivation runtime unavailable");
        self.runtime
            .get()
            .map_err(unavailable)?
            .execute(async move { work() })
            .await
            .map_err(unavailable)
    }
}

impl Plugin for SessionDerivationPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn Commands>()
            .provide::<dyn categories::v1::SessionCategorization>()
            .extend::<activation::point::Point>();
    }

    async fn deactivate(&self, _cx: &mut author::Deactivation) -> author::Result<()> {
        self.runtime
            .release(Duration::from_secs(5))
            .await
            .map_err(|error| author::Error::failed(error.to_string()))
    }
}

impl activation::point::Behavior for SessionDerivationPlugin {
    fn contributions(
        &self,
        _cx: &Call,
    ) -> impl Future<Output = author::Result<ActivationContributions>> + Send {
        std::future::ready(activation::contributions(&commands(), &[]))
    }
}

impl Commands for SessionDerivationPlugin {
    fn list(&self, _cx: &Call) -> impl Future<Output = author::Result<CommandList>> + Send {
        std::future::ready(Err(author::Error::service(
            "unsupported_operation",
            "session derivation commands are contributed, not listed",
        )))
    }

    async fn invoke(
        &self,
        cx: &Call,
        request: InvokeCommandRequest,
    ) -> author::Result<InvokeCommandResponse> {
        let context = bcode_plugin_sdk::definition::product_service_context(
            cx,
            PLUGIN_ID,
            bcode_command::contract::INTERFACE_ID_STR,
            bcode_command::contract::OP_INVOKE.as_str(),
            ServiceEventEmitter::default(),
        )?;
        self.run(move || invoke_command(&context, request)).await?
    }
}

impl categories::v1::SessionCategorization for SessionDerivationPlugin {
    async fn categorize(
        &self,
        cx: &Call,
        request: categories::CategorizeRequest,
    ) -> author::Result<categories::CategorizeResponse> {
        let context = bcode_plugin_sdk::definition::product_service_context(
            cx,
            PLUGIN_ID,
            categories::INTERFACE_ID_STR,
            categories::OP_CATEGORIZE.as_str(),
            ServiceEventEmitter::default(),
        )?;
        self.run(move || categorization::categorize(&context, request))
            .await
    }

    fn rank(
        &self,
        _cx: &Call,
        request: categories::RankRequest,
    ) -> impl Future<Output = author::Result<categories::RankResponse>> + Send {
        std::future::ready(categorization::rank_bounded(request))
    }
}

fn commands() -> Vec<CommandContribution> {
    vec![
        command(
            COPY_SESSION_ID_COMMAND_ID,
            "copy-session-id",
            "Copy Session ID",
            "Copy the current session ID to the clipboard and display its full value",
        ),
        command(
            FORK_COMMAND_ID,
            "fork",
            "Fork Session",
            "Create a new session before a selected prompt sequence",
        ),
        command(
            CLONE_COMMAND_ID,
            "clone",
            "Clone Session",
            "Copy the stable current conversation into a new session",
        ),
    ]
}

fn command(id: &str, slash_name: &str, title: &str, description: &str) -> CommandContribution {
    CommandContribution {
        id: id.to_owned(),
        title: title.to_owned(),
        description: Some(description.to_owned()),
        category: Some("session".to_owned()),
        surfaces: BTreeSet::from([CommandSurface::Palette, CommandSurface::Slash]),
        slash: Some(SlashCommandContribution {
            name: slash_name.to_owned(),
            aliases: BTreeSet::new(),
        }),
        arguments: Vec::new(),
        session: CommandSessionRequirement::Required,
        execution: CommandExecution::Immediate,
        owner: CommandOwner::Plugin {
            plugin_id: PLUGIN_ID.to_owned(),
        },
        action: CommandAction::Plugin {
            plugin_id: PLUGIN_ID.to_owned(),
            command_id: id.to_owned(),
        },
        caller_execution: false,
        workspace: bcode_command::CommandWorkspaceRequirement::Required,
    }
}

#[allow(clippy::too_many_lines)]
fn invoke_command(
    context: &NativeServiceContext,
    request: InvokeCommandRequest,
) -> author::Result<InvokeCommandResponse> {
    let Some(command_context) = request.context else {
        return Err(author::Error::service(
            "session_required",
            "command requires session context",
        ));
    };
    let Some(session_id) = command_context.session() else {
        return Err(author::Error::service(
            "session_required",
            "command requires an active session",
        ));
    };
    if request.command_id == COPY_SESSION_ID_COMMAND_ID {
        return Ok(copy_session_id_response(session_id));
    }
    let snapshot = match call_derivation_service::<client::SnapshotEndpoint>(
        context,
        &request.command_id,
        &client::SnapshotRequest {
            request: derivation::SnapshotRequest {
                session_id: session_id.into(),
            },
        },
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => return Err(author::Error::service("snapshot_failed", error)),
    };
    let args = parse_arguments(request.args.get("arguments").map_or("", String::as_str));
    let (operation_kind, cutoff_sequence, selected_source_sequence, default_prefix) =
        match request.command_id.as_str() {
            CLONE_COMMAND_ID => ("clone", snapshot.latest_sequence, None, "clone"),
            FORK_COMMAND_ID => {
                let Some(sequence) = args
                    .get("sequence")
                    .and_then(|value| value.parse::<u64>().ok())
                else {
                    return prompt_selection_fallback(
                        context,
                        &request.command_id,
                        session_id,
                        snapshot.generation,
                    );
                };
                ("fork", sequence.saturating_sub(1), Some(sequence), "fork")
            }
            _ => {
                return Err(author::Error::service(
                    "unknown_command",
                    "unknown session derivation command",
                ));
            }
        };
    let destination_name = args.get("name").cloned().or_else(|| {
        snapshot
            .title
            .as_ref()
            .map(|title| format!("[{default_prefix}] {title}"))
    });
    let authoritative_draft = match selected_source_sequence {
        Some(sequence) => match call_derivation_service::<client::PromptEndpoint>(
            context,
            &request.command_id,
            &client::PromptRequest {
                request: derivation::PromptRequest {
                    session_id: session_id.into(),
                    generation: snapshot.generation,
                    sequence,
                },
            },
        ) {
            Ok(text) => Some(text),
            Err(error) => return Err(author::Error::service("prompt_failed", error)),
        },
        None => None,
    };
    let derive = derivation::DeriveRequest {
        version: SESSION_DERIVATION_CONTRACT_VERSION,
        operation_id: SessionDerivationOperationId::new().0.into(),
        idempotency_key: format!("{}-{}", operation_kind, SessionDerivationOperationId::new()),
        source: snapshot,
        source_policy: derivation::SourcePolicy::ExactGeneration,
        cutoff_sequence,
        destination_working_directory: None,
        destination_name,
        initial_draft: authoritative_draft,
        lineage: derivation::Lineage {
            producer: PLUGIN_ID.to_owned(),
            operation_kind: format!("{PLUGIN_ID}/{operation_kind}"),
            selected_source_sequence,
        },
    };
    let outcome = match call_derivation_service::<client::DeriveEndpoint>(
        context,
        &request.command_id,
        &client::DeriveRequest { request: derive },
    ) {
        Ok(outcome) => outcome,
        Err(error) => return Err(author::Error::service("derivation_failed", error)),
    };
    let derivation::TerminalOutcome::Succeeded { session } = outcome else {
        return Err(author::Error::service(
            "derivation_incomplete",
            "session derivation did not succeed",
        ));
    };
    Ok(InvokeCommandResponse {
        success: true,
        message: Some(format!("Created {}", session.title)),
        updated_model: None,
        updated_provider: None,
        updated_thinking: None,
        effects: vec![CommandEffect::open_session(
            session.session_id.into(),
            if operation_kind == "fork" {
                SessionOpenFocus::Composer
            } else {
                SessionOpenFocus::Default
            },
        )],
    })
}

fn prompt_selection_fallback(
    context: &NativeServiceContext,
    invocation_id: &str,
    session_id: bcode_session_models::SessionId,
    generation: u64,
) -> author::Result<InvokeCommandResponse> {
    let page = match call_derivation_service::<client::PromptsEndpoint>(
        context,
        invocation_id,
        &client::PromptsRequest {
            request: derivation::PromptsRequest {
                session_id: session_id.into(),
                generation,
                before_sequence: None,
                limit: 50,
            },
        },
    ) {
        Ok(page) => page,
        Err(error) => return Err(author::Error::service("prompts_failed", error)),
    };
    if page.candidates.is_empty() {
        return Err(author::Error::service(
            "no_prompts",
            "no user prompts are available to fork",
        ));
    }
    let mut text = String::from("Select a prompt sequence and run `/fork sequence=<n>`:\n\n");
    for candidate in &page.candidates {
        let preview = candidate.preview.replace('\n', " ");
        let _ = writeln!(text, "* `{}` — {}", candidate.sequence, preview);
    }
    Ok(InvokeCommandResponse {
        success: true,
        message: Some("Select a prompt to fork".to_owned()),
        updated_model: None,
        updated_provider: None,
        updated_thinking: None,
        effects: vec![
            CommandEffect::AppendText {
                text,
                format: bcode_command::CommandTextFormat::Markdown,
            },
            CommandEffect::OpenPluginSurface {
                surface_kind: "session-derivation.fork-select".to_owned(),
                instance_id: format!("fork-select-{session_id}"),
                options: serde_json::json!({
                    "session_id": session_id,
                    "generation": generation,
                    "candidates": page.candidates,
                }),
            },
        ],
    })
}

/// Call one `session-derivation/v1` operation over the command's invocation bridge.
fn call_derivation_service<E: TypedServiceEndpoint>(
    context: &NativeServiceContext,
    invocation_id: &str,
    request: &E::Request,
) -> Result<E::Response, String> {
    let (operation, payload) = bcode_model::host_operation::bridge_call::<E>(request)
        .map_err(|error| error.to_string())?;
    let response = context
        .bridge
        .request(&ServiceBridgeRequest::InvokeService(
            ToolInvocationServiceRequest {
                invocation_id: invocation_id.to_owned(),
                request_id: format!("{invocation_id}-session-derivation"),
                route_id: None,
                interface_id: derivation::INTERFACE_ID_STR.to_owned(),
                operation,
                payload,
            },
        ))
        .map_err(|error| error.to_string())?;
    match response {
        ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Responded { payload }) => {
            serde_json::from_value(payload).map_err(|error| error.to_string())
        }
        ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Failed {
            message, ..
        }) => Err(message),
        ServiceBridgeResponse::Service(ToolInvocationServiceResolution::Cancelled) => {
            Err("session derivation cancelled".to_owned())
        }
        ServiceBridgeResponse::Service(_) => {
            Err("session derivation service unavailable".to_owned())
        }
    }
}

fn copy_session_id_response(session_id: bcode_session_models::SessionId) -> InvokeCommandResponse {
    let text = session_id.to_string();
    InvokeCommandResponse {
        success: true,
        message: None,
        updated_model: None,
        updated_provider: None,
        updated_thinking: None,
        effects: vec![
            CommandEffect::CopyText { text: text.clone() },
            CommandEffect::AppendText {
                text: format!("Session ID: {text}"),
                format: bcode_command::CommandTextFormat::PlainText,
            },
        ],
    }
}

fn parse_arguments(arguments: &str) -> BTreeMap<String, String> {
    arguments
        .split_whitespace()
        .filter_map(|part| part.split_once('='))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

#[must_use]
pub fn session_derivation_tui_registry() -> bcode_plugin_sdk::tui::PluginTuiRegistry {
    let mut registry = bcode_plugin_sdk::tui::PluginTuiRegistry::default();
    for (action, keys) in [
        ("close", vec!["esc", "q"]),
        ("previous", vec!["up"]),
        ("next", vec!["down"]),
        ("select", vec!["enter"]),
    ] {
        registry.register_keymap_action(bcode_plugin_sdk::tui::keymap::KeymapAction {
            id: format!("session-derivation.{action}"),
            scope: "session-derivation".into(),
            description: action.into(),
            defaults: keys.into_iter().map(str::to_owned).collect(),
        });
    }
    registry.register_factory(Box::new(ForkSelectSurfaceFactory));
    registry
}

struct ForkSelectSurfaceFactory;

impl bcode_plugin_sdk::tui::PluginTuiSurfaceFactory for ForkSelectSurfaceFactory {
    fn surface_kind(&self) -> &'static str {
        "session-derivation.fork-select"
    }

    fn open(
        &self,
        request: bcode_plugin_sdk::tui::PluginTuiSurfaceOpenRequest,
    ) -> bcode_plugin_sdk::tui::PluginTuiSurfaceFuture {
        Box::pin(async move {
            let candidates = serde_json::from_value::<Vec<derivation::PromptCandidate>>(
                request
                    .options
                    .get("candidates")
                    .cloned()
                    .unwrap_or_default(),
            )?;
            Ok(Box::new(ForkSelectSurface {
                candidates,
                hint: String::new(),
                selected: 0,
            })
                as bcode_plugin_sdk::tui::BoxedPluginTuiSurface)
        })
    }
}

struct ForkSelectSurface {
    hint: String,
    candidates: Vec<derivation::PromptCandidate>,
    selected: usize,
}

impl ForkSelectSurface {
    fn selected_outcome(&self) -> Option<serde_json::Value> {
        let candidate = self.candidates.get(self.selected)?;
        let outcome = bcode_plugin_sdk::tui::PluginTuiSurfaceOutcome {
            status: Some("creating fork…".to_owned()),
            append_text: None,
            invoke_command: Some(CommandAction::Plugin {
                plugin_id: PLUGIN_ID.to_owned(),
                command_id: FORK_COMMAND_ID.to_owned(),
            }),
            command_args: BTreeMap::from([("sequence".to_owned(), candidate.sequence.to_string())]),
            set_session_working_directory: None,
        };
        serde_json::to_value(outcome).ok()
    }
    fn render_with_presentation(
        &self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&bcode_plugin_sdk::tui::PluginTuiTheme>,
    ) {
        let canvas = theme.map_or_else(Style::new, |theme| theme.canvas);
        let text = theme.map_or_else(Style::new, |theme| theme.text);
        let focused = theme.map_or_else(
            || Style::new().add_modifier(Modifier::BOLD),
            |theme| theme.focused.add_modifier(Modifier::BOLD),
        );
        let selected = theme.map_or_else(
            || Style::new().add_modifier(Modifier::REVERSED),
            |theme| theme.selection,
        );
        frame.fill(LocalRect::terminal(area), " ", canvas);
        frame.write_line(
            LocalRect::terminal(Rect::new(area.x, area.y, area.width, 1)),
            &Line::from_spans(vec![Span::styled(
                "Select the prompt to edit in the fork",
                focused,
            )]),
        );
        frame.write_line(
            LocalRect::terminal(Rect::new(area.x, area.y.saturating_add(1), area.width, 1)),
            &Line::from(self.hint.clone()),
        );
        for (index, candidate) in self
            .candidates
            .iter()
            .take(usize::from(area.height.saturating_sub(2)))
            .enumerate()
        {
            let style = if index == self.selected {
                selected
            } else {
                text
            };
            frame.write_line(
                LocalRect::terminal(Rect::new(
                    area.x,
                    area.y
                        .saturating_add(u16::try_from(index + 2).unwrap_or(u16::MAX)),
                    area.width,
                    1,
                )),
                &Line::from_spans(vec![Span::styled(
                    format!(
                        "{}  {}",
                        candidate.sequence,
                        candidate.preview.replace('\n', " ")
                    ),
                    style,
                )]),
            );
        }
    }
}

impl bcode_plugin_sdk::tui::PluginTuiSurface for ForkSelectSurface {
    fn id(&self) -> &'static str {
        "session-derivation.fork-select"
    }

    fn title(&self) -> &'static str {
        "Fork Session"
    }

    fn render(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        self.render_with_presentation(area, frame, None);
    }

    fn render_with_theme(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&bcode_plugin_sdk::tui::PluginTuiTheme>,
    ) {
        self.render_with_presentation(area, frame, theme);
    }

    fn render_with_host(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&bcode_plugin_sdk::tui::PluginTuiTheme>,
        host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
    ) {
        self.hint = ["previous", "next", "select", "close"]
            .map(|action| {
                let keys = host
                    .keymap_keys(
                        "session-derivation",
                        &format!("session-derivation.{action}"),
                    )
                    .join("/");
                if keys.is_empty() {
                    format!("{action} (unbound)")
                } else {
                    format!("{keys}: {action}")
                }
            })
            .join("  ");
        self.render_with_presentation(area, frame, theme);
    }

    fn handle_event(
        &mut self,
        event: &Event,
        host: &dyn bcode_plugin_sdk::tui::PluginTuiHost,
    ) -> bcode_plugin_sdk::tui::PluginTuiAction {
        let Event::Key(key) = event else {
            return bcode_plugin_sdk::tui::PluginTuiAction::None;
        };
        match host.keymap_action("session-derivation", *key).as_deref() {
            Some("session-derivation.close") => {
                bcode_plugin_sdk::tui::PluginTuiAction::Close { outcome: None }
            }
            Some("session-derivation.previous") => {
                self.selected = self.selected.saturating_sub(1);
                bcode_plugin_sdk::tui::PluginTuiAction::Redraw
            }
            Some("session-derivation.next") => {
                self.selected = self
                    .selected
                    .saturating_add(1)
                    .min(self.candidates.len().saturating_sub(1));
                bcode_plugin_sdk::tui::PluginTuiAction::Redraw
            }
            Some("session-derivation.select") => {
                if self.candidates.get(self.selected).is_none() {
                    return bcode_plugin_sdk::tui::PluginTuiAction::None;
                }
                bcode_plugin_sdk::tui::PluginTuiAction::Close {
                    outcome: self.selected_outcome(),
                }
            }
            _ => bcode_plugin_sdk::tui::PluginTuiAction::None,
        }
    }
}

/// Component capabilities retained by the same shared plugin instance.
#[must_use]
pub fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    bcode_plugin_sdk::definition::ProductRegistrations {
        frontend: Some(session_derivation_tui_registry),
        ..bcode_plugin_sdk::definition::ProductRegistrations::default()
    }
}

bcode_plugin_sdk::declared_plugin!(
    SessionDerivationPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            bcode_command::contract::SERVICE_DESCRIPTOR,
            bcode_command::bpdl::SERVICE_PACKAGES
        ),
        (
            categories::SERVICE_DESCRIPTOR,
            bcode_plugin_sdk::categorization::bpdl::SERVICE_PACKAGES
        ),
    ],
    frontend = product_registrations(),
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fork_selector_remap_and_unbind_change_dispatch_keys() {
        let definitions = session_derivation_tui_registry();
        let mut registry = bcode_plugin_sdk::tui::keymap::KeymapRegistry::default();
        registry
            .register_all(definitions.keymap_actions().iter().cloned())
            .unwrap();
        registry
            .configure(BTreeMap::from([(
                "session-derivation".into(),
                BTreeMap::from([
                    ("ctrl+n".into(), "session-derivation.next".into()),
                    ("q".into(), String::new()),
                ]),
            )]))
            .unwrap();
        let parse = |key| bmux_keyboard::parse_key_stroke(key).unwrap();
        assert_eq!(
            registry.action_for_key("session-derivation", parse("down")),
            None
        );
        assert_eq!(
            registry.action_for_key("session-derivation", parse("q")),
            None
        );
        assert_eq!(
            registry.action_for_key("session-derivation", parse("ctrl+n")),
            Some("session-derivation.next")
        );
        assert_eq!(
            registry.keys_for_action("session-derivation", "session-derivation.next"),
            ["ctrl+n"]
        );
    }

    #[test]
    fn commands_are_plugin_owned_first_class_entries() {
        let commands = commands();
        assert_eq!(commands.len(), 3);
        for (command, slash) in commands.iter().zip(["copy-session-id", "fork", "clone"]) {
            assert_eq!(command.slash_name(), Some(slash));
            assert_eq!(command.session, CommandSessionRequirement::Required);
            assert!(command.surfaces.contains(&CommandSurface::Palette));
            assert!(command.surfaces.contains(&CommandSurface::Slash));
            assert!(matches!(
                &command.action,
                CommandAction::Plugin { plugin_id, .. } if plugin_id == PLUGIN_ID
            ));
        }
    }

    #[test]
    fn copy_session_id_uses_canonical_context_without_service_access() {
        let context: NativeServiceContext = serde_json::from_value(serde_json::json!({
            "plugin_id": PLUGIN_ID,
            "request": {
                "interface_id": bcode_command::contract::INTERFACE_ID_STR,
                "operation": bcode_command::contract::OP_INVOKE.as_str(),
                "payload": []
            }
        }))
        .expect("context without a service bridge");
        let session_id = "12345678-1234-5678-9abc-123456789abc"
            .parse::<bcode_session_models::SessionId>()
            .expect("session ID");
        let mut request = InvokeCommandRequest {
            command_id: COPY_SESSION_ID_COMMAND_ID.to_owned(),
            args: BTreeMap::from([("session_id".to_owned(), "untrusted".to_owned())]),
            context: Some(bcode_command::CommandInvocationContext::new(
                Some(session_id),
                &std::env::temp_dir(),
            )),
        };
        let response = invoke_command(&context, request.clone()).expect("copy response");
        assert!(response.success);
        assert_eq!(
            response.effects,
            vec![
                CommandEffect::CopyText {
                    text: "12345678-1234-5678-9abc-123456789abc".to_owned(),
                },
                CommandEffect::AppendText {
                    text: "Session ID: 12345678-1234-5678-9abc-123456789abc".to_owned(),
                    format: bcode_command::CommandTextFormat::PlainText,
                },
            ]
        );
        request.context.as_mut().expect("context").session_id = None;
        assert!(invoke_command(&context, request.clone()).is_err());
        request.context = None;
        assert!(invoke_command(&context, request).is_err());
    }

    #[test]
    fn fork_surface_selection_returns_plugin_command_continuation() {
        let mut surface = ForkSelectSurface {
            hint: String::new(),
            candidates: vec![
                derivation::PromptCandidate {
                    sequence: 4,
                    timestamp_ms: 1,
                    preview: "first".to_owned(),
                    truncated: false,
                },
                derivation::PromptCandidate {
                    sequence: 9,
                    timestamp_ms: 2,
                    preview: "second".to_owned(),
                    truncated: false,
                },
            ],
            selected: 0,
        };
        surface.selected = 1;
        let outcome: bcode_plugin_sdk::tui::PluginTuiSurfaceOutcome =
            serde_json::from_value(surface.selected_outcome().expect("outcome"))
                .expect("typed outcome");
        assert_eq!(
            outcome.command_args.get("sequence").map(String::as_str),
            Some("9")
        );
        assert!(matches!(
            outcome.invoke_command,
            Some(CommandAction::Plugin { ref plugin_id, ref command_id })
                if plugin_id == PLUGIN_ID && command_id == FORK_COMMAND_ID
        ));
    }

    #[test]
    fn renderer_neutral_argument_parser_preserves_sequence_and_name() {
        assert_eq!(
            parse_arguments("sequence=42 name=branch"),
            BTreeMap::from([
                ("name".to_owned(), "branch".to_owned()),
                ("sequence".to_owned(), "42".to_owned()),
            ])
        );
    }

    #[test]
    fn a_failed_runtime_start_is_reported_and_retried() {
        use bcode_model_provider_runtime::{ProviderRuntime, ProviderRuntimeError};
        use std::sync::atomic::{AtomicBool, Ordering};
        static FAILED: AtomicBool = AtomicBool::new(false);
        let plugin = SessionDerivationPlugin {
            runtime: RetainedRuntime::starting_with(|| {
                if FAILED.swap(true, Ordering::SeqCst) {
                    ProviderRuntime::new()
                } else {
                    Err(ProviderRuntimeError::StartupDropped)
                }
            }),
        };
        let failed = futures::executor::block_on(plugin.run(|| ())).unwrap_err();
        assert_eq!(failed.service_code(), Some("unavailable"));
        futures::executor::block_on(plugin.run(|| ())).unwrap();
    }

    #[test]
    fn work_an_abandoned_call_left_running_ends_before_deactivation_does() {
        use futures::FutureExt as _;
        let plugin = SessionDerivationPlugin::default();
        let (started, running) = std::sync::mpsc::channel();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let (ended, end) = std::sync::mpsc::channel();
        let mut call = Box::pin(plugin.run(move || {
            started.send(()).unwrap();
            let _ = finished.recv();
            ended.send(()).unwrap();
        }));
        assert!((&mut call).now_or_never().is_none());
        running.recv().unwrap();
        // The caller stops waiting while the work still waits for its host.
        drop(call);
        finish.send(()).unwrap();
        futures::executor::block_on(plugin.runtime.release(Duration::from_secs(5))).unwrap();
        end.try_recv().expect("deactivation waited for the work");
        let refused = futures::executor::block_on(plugin.run(|| ())).unwrap_err();
        assert_eq!(refused.service_code(), Some("unavailable"));
    }
}
