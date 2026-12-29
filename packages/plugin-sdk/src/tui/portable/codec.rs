//! Crossing [`Request`] and [`Response`] as `tui-frontend/v10` operations.
//!
//! A request is sent as the generated client's invocation of the operation it is (an
//! extension call); its answer is that operation's response frame. BMUX terminal input
//! crosses as BMUX's terminal input contract (`bmux.tui_input`, converted by
//! `bmux_tui::input_contract`), the resolved [`Bindings`] as the contract's `bindings`, and
//! payloads other models own as their JSON.

use super::contract::{self, client};
use super::{
    Binding, Bindings, Descriptor, MAX_MESSAGE_BYTES, MAX_STATUS_REPORT_BYTES, Projection, Request,
    Response, Viewport, keep_latest, scene, visual,
};
use crate::definition::PluginResult;
use crate::definition::extensions::{endpoint_extension_call, endpoint_extension_response};
use crate::tui::{PluginTuiSessionState, PluginTuiSessionStatus};
use bmux_plugin_sdk::PluginCommandError;
use bmux_plugin_sdk::TypedServiceEndpoint;
use serde::Serialize;
use serde::de::DeserializeOwned;

fn invalid() -> PluginCommandError {
    PluginCommandError::invalid_arguments("invalid frontend operation")
}

pub(super) fn json<T: Serialize>(value: &T) -> PluginResult<serde_json::Value> {
    serde_json::to_value(value).map_err(|_| invalid())
}

pub(super) fn value<T: DeserializeOwned>(value: serde_json::Value) -> Option<T> {
    serde_json::from_value(value).ok()
}

fn decoded<E: TypedServiceEndpoint>(payload: &[u8]) -> Option<E::Request>
where
    E::Request: DeserializeOwned,
{
    crate::decode_endpoint_request_payload::<E>(payload).ok()
}

fn read<T: DeserializeOwned>(json: serde_json::Value) -> PluginResult<T> {
    value(json).ok_or_else(|| PluginCommandError::failed("invalid selected frontend response"))
}

fn answer<E: TypedServiceEndpoint>(payload: &[u8]) -> PluginResult<E::Response> {
    crate::decode_endpoint_response_payload::<E>(payload)
        .map_err(|_| PluginCommandError::failed("invalid selected frontend response"))
}

fn bindings(bindings: &Bindings) -> contract::Bindings {
    contract::Bindings {
        labels: bindings.labels.clone(),
        actions: bindings
            .actions
            .iter()
            .map(|binding| contract::Binding {
                scope: binding.scope.clone(),
                stroke: binding.stroke.into(),
                action: binding.action.clone(),
                overridden: binding.overridden,
            })
            .collect(),
        edit: bindings.edit.clone().map(Into::into),
        selection: bindings.selection.map(Into::into),
        submits: bindings.submits,
    }
}

fn from_bindings(bindings: contract::Bindings) -> Bindings {
    Bindings {
        labels: bindings.labels,
        actions: bindings
            .actions
            .into_iter()
            .map(|binding| Binding {
                scope: binding.scope,
                stroke: binding.stroke.into(),
                action: binding.action,
                overridden: binding.overridden,
            })
            .collect(),
        edit: bindings.edit.map(Into::into),
        selection: bindings.selection.map(Into::into),
        submits: bindings.submits,
    }
}

fn viewport(viewport: &Viewport) -> PluginResult<contract::Viewport> {
    Ok(contract::Viewport {
        width: viewport.width,
        height: viewport.height,
        logical_row_offset: viewport.logical_row_offset,
        theme: viewport.theme.as_ref().map(json).transpose()?,
    })
}

fn from_viewport(viewport: contract::Viewport) -> Option<Viewport> {
    Some(Viewport {
        width: viewport.width,
        height: viewport.height,
        logical_row_offset: viewport.logical_row_offset,
        theme: match viewport.theme {
            Some(theme) => Some(value(theme)?),
            None => None,
        },
    })
}

impl Request {
    /// The `tui-frontend/v10` operation this request is sent as.
    #[must_use]
    pub const fn operation(&self) -> bmux_plugin_sdk::OperationId {
        match self {
            Self::Describe => contract::OP_DESCRIBE,
            Self::Open { .. } => contract::OP_OPEN,
            Self::OpenInteraction { .. } => contract::OP_OPEN_INTERACTION,
            Self::ShowInteraction { .. } => contract::OP_SHOW_INTERACTION,
            Self::TakeInteractionInput { .. } => contract::OP_TAKE_INTERACTION_INPUT,
            Self::Prepare { .. } => contract::OP_PREPARE,
            Self::Input { .. } => contract::OP_INPUT,
            Self::Update { .. } => contract::OP_UPDATE,
            Self::Edit { .. } => contract::OP_EDIT,
            Self::EditStatus { .. } => contract::OP_EDIT_STATUS,
            Self::NavigationFinished { .. } => contract::OP_NAVIGATION_FINISHED,
            Self::Effects { .. } => contract::OP_EFFECTS,
            Self::PageMessage { .. } => contract::OP_PAGE_MESSAGE,
            Self::Close { .. } => contract::OP_CLOSE,
            Self::Configure { .. } => contract::OP_CONFIGURE,
            Self::Command { .. } => contract::OP_RUN_COMMAND,
            Self::DrainText => contract::OP_DRAIN_TEXT,
            Self::ReportStatus { .. } => contract::OP_REPORT_STATUS,
            Self::ActivateComposer { .. } => contract::OP_ACTIVATE_COMPOSER,
            Self::RenderVisual(_) => contract::OP_RENDER_VISUAL,
            Self::VisualArtifact { .. } => contract::OP_VISUAL_ARTIFACT,
            Self::VisualEvent(_) => contract::OP_VISUAL_EVENT,
            Self::VisualViewport(_) => contract::OP_VISUAL_VIEWPORT,
        }
    }

    /// This request's extension call: the generated client's invocation of the
    /// operation it is.
    ///
    /// # Errors
    /// Returns an error when the request cannot be encoded.
    // One arm per contract operation: the table reads better whole than split.
    #[allow(clippy::too_many_lines)]
    pub fn call(&self) -> PluginResult<Vec<u8>> {
        match self {
            Self::Describe => endpoint_extension_call::<client::DescribeEndpoint>(&()),
            Self::Open { kind, request } => {
                endpoint_extension_call::<client::OpenEndpoint>(&client::OpenRequest {
                    request: contract::OpenRequest {
                        kind: kind.clone(),
                        request: json(request)?,
                    },
                })
            }
            Self::OpenInteraction { kind, snapshot } => {
                endpoint_extension_call::<client::OpenInteractionEndpoint>(
                    &client::OpenInteractionRequest {
                        request: contract::OpenInteractionRequest {
                            kind: kind.clone(),
                            snapshot: snapshot.clone(),
                        },
                    },
                )
            }
            Self::ShowInteraction { resource, snapshot } => {
                endpoint_extension_call::<client::ShowInteractionEndpoint>(
                    &client::ShowInteractionRequest {
                        request: contract::InteractionSnapshotRequest {
                            resource: (*resource).into(),
                            snapshot: snapshot.clone(),
                        },
                    },
                )
            }
            Self::TakeInteractionInput { resource } => {
                endpoint_extension_call::<client::TakeInteractionInputEndpoint>(
                    &client::TakeInteractionInputRequest {
                        resource: (*resource).into(),
                    },
                )
            }
            Self::Prepare {
                resource,
                viewport: view,
                bindings,
            } => endpoint_extension_call::<client::PrepareEndpoint>(&client::PrepareRequest {
                request: contract::PrepareRequest {
                    resource: (*resource).into(),
                    viewport: viewport(view)?,
                    bindings: self::bindings(bindings),
                },
            }),
            Self::Input {
                resource,
                expected_revision,
                event,
                bindings,
                focused,
            } => endpoint_extension_call::<client::InputEndpoint>(&client::InputRequest {
                request: contract::InputRequest {
                    resource: (*resource).into(),
                    expected_revision: *expected_revision,
                    event: event.clone().into(),
                    bindings: self::bindings(bindings),
                    focused: *focused,
                },
            }),
            Self::Update { resource, update } => {
                endpoint_extension_call::<client::UpdateEndpoint>(&client::UpdateRequest {
                    request: contract::UpdateRequest {
                        resource: (*resource).into(),
                        update: json(update)?,
                    },
                })
            }
            Self::Edit {
                resource,
                expected_revision,
                edit,
            } => endpoint_extension_call::<client::EditEndpoint>(&client::EditRequest {
                request: contract::EditRequest {
                    resource: (*resource).into(),
                    expected_revision: *expected_revision,
                    edit: json(edit)?,
                },
            }),
            Self::EditStatus { resource } => {
                endpoint_extension_call::<client::EditStatusEndpoint>(&client::EditStatusRequest {
                    resource: (*resource).into(),
                })
            }
            Self::NavigationFinished {
                resource,
                session_id,
                result,
            } => endpoint_extension_call::<client::NavigationFinishedEndpoint>(
                &client::NavigationFinishedRequest {
                    request: contract::NavigationFinishedRequest {
                        resource: (*resource).into(),
                        session_id: (*session_id).into(),
                        result: result.clone(),
                    },
                },
            ),
            Self::Effects { resource } => {
                endpoint_extension_call::<client::EffectsEndpoint>(&client::EffectsRequest {
                    resource: (*resource).into(),
                })
            }
            Self::PageMessage { resource, message } => endpoint_extension_call::<
                client::PageMessageEndpoint,
            >(&client::PageMessageRequest {
                request: contract::PageMessageRequest {
                    resource: (*resource).into(),
                    message: json(message)?,
                },
            }),
            Self::Close { resource } => {
                endpoint_extension_call::<client::CloseEndpoint>(&client::CloseRequest {
                    resource: (*resource).into(),
                })
            }
            Self::Configure { configuration } => {
                endpoint_extension_call::<client::ConfigureEndpoint>(&client::ConfigureRequest {
                    configuration: json(configuration)?,
                })
            }
            Self::Command { id } => {
                endpoint_extension_call::<client::RunCommandEndpoint>(&client::RunCommandRequest {
                    id: id.clone(),
                })
            }
            Self::DrainText => endpoint_extension_call::<client::DrainTextEndpoint>(&()),
            Self::ReportStatus { status } => {
                endpoint_extension_call::<client::ReportStatusEndpoint>(
                    &client::ReportStatusRequest {
                        status: self::status(status),
                    },
                )
            }
            Self::ActivateComposer { document } => {
                endpoint_extension_call::<client::ActivateComposerEndpoint>(
                    &client::ActivateComposerRequest {
                        document: document.as_ref().clone().into(),
                    },
                )
            }
            Self::RenderVisual(request) => endpoint_extension_call::<client::RenderVisualEndpoint>(
                &client::RenderVisualRequest {
                    request: visual::request(request)?,
                },
            ),
            Self::VisualArtifact { adapter, chunk } => {
                endpoint_extension_call::<client::VisualArtifactEndpoint>(
                    &client::VisualArtifactRequest {
                        request: visual::artifact(adapter, chunk),
                    },
                )
            }
            Self::VisualEvent(event) => endpoint_extension_call::<client::VisualEventEndpoint>(
                &client::VisualEventRequest {
                    request: contract::VisualEventRequest {
                        identity: event.identity.clone(),
                        event: event.event.clone().into(),
                        bindings: self::bindings(&event.bindings),
                        input_only: event.input_only,
                    },
                },
            ),
            Self::VisualViewport(viewport) => endpoint_extension_call::<
                client::VisualViewportEndpoint,
            >(&client::VisualViewportRequest {
                request: contract::VisualViewportRequest {
                    adapter: viewport.adapter.clone(),
                    invocation_id: viewport.invocation_id.clone(),
                    schema: viewport.schema.clone(),
                    columns: viewport.columns,
                    rows: viewport.rows,
                },
            }),
        }
    }

    /// Read an extension call of this contract; `None` when `payload` is not one or does
    /// not carry a well-formed request.
    #[must_use]
    pub fn decode_call(payload: &[u8]) -> Option<Self> {
        let invocation = crate::definition::extensions::decode_extension_call(payload)
            .filter(|invocation| invocation.interface_id == contract::INTERFACE_ID_STR)?;
        Self::decode(&invocation.operation, &invocation.payload)
    }

    /// Read a call of `operation` carrying its request `frame`; `None` when either is not
    /// the contract's.
    #[must_use]
    pub fn decode(operation: &str, frame: &[u8]) -> Option<Self> {
        let is = |endpoint: bmux_plugin_sdk::OperationId| operation == endpoint.as_str();
        if is(contract::OP_DESCRIBE) {
            decoded::<client::DescribeEndpoint>(frame).map(|()| Self::Describe)
        } else if is(contract::OP_OPEN) {
            let call = decoded::<client::OpenEndpoint>(frame)?.request;
            Some(Self::Open {
                kind: call.kind,
                request: value(call.request)?,
            })
        } else if is(contract::OP_PREPARE) {
            let call = decoded::<client::PrepareEndpoint>(frame)?.request;
            Some(Self::Prepare {
                resource: call.resource.into_inner(),
                viewport: Box::new(from_viewport(call.viewport)?),
                bindings: from_bindings(call.bindings),
            })
        } else if is(contract::OP_INPUT) {
            let call = decoded::<client::InputEndpoint>(frame)?.request;
            Some(Self::Input {
                resource: call.resource.into_inner(),
                expected_revision: call.expected_revision,
                event: call.event.into(),
                bindings: from_bindings(call.bindings),
                focused: call.focused,
            })
        } else if is(contract::OP_UPDATE) {
            let call = decoded::<client::UpdateEndpoint>(frame)?.request;
            Some(Self::Update {
                resource: call.resource.into_inner(),
                update: value(call.update)?,
            })
        } else if is(contract::OP_EDIT) {
            let call = decoded::<client::EditEndpoint>(frame)?.request;
            Some(Self::Edit {
                resource: call.resource.into_inner(),
                expected_revision: call.expected_revision,
                edit: Box::new(value(call.edit)?),
            })
        } else if is(contract::OP_EDIT_STATUS) {
            let call = decoded::<client::EditStatusEndpoint>(frame)?;
            Some(Self::EditStatus {
                resource: call.resource.into_inner(),
            })
        } else if is(contract::OP_NAVIGATION_FINISHED) {
            let call = decoded::<client::NavigationFinishedEndpoint>(frame)?.request;
            Some(Self::NavigationFinished {
                resource: call.resource.into_inner(),
                session_id: call.session_id.into(),
                result: call.result,
            })
        } else if is(contract::OP_EFFECTS) {
            let call = decoded::<client::EffectsEndpoint>(frame)?;
            Some(Self::Effects {
                resource: call.resource.into_inner(),
            })
        } else if is(contract::OP_PAGE_MESSAGE) {
            let call = decoded::<client::PageMessageEndpoint>(frame)?.request;
            Some(Self::PageMessage {
                resource: call.resource.into_inner(),
                message: value(call.message)?,
            })
        } else if is(contract::OP_CLOSE) {
            let call = decoded::<client::CloseEndpoint>(frame)?;
            Some(Self::Close {
                resource: call.resource.into_inner(),
            })
        } else if is(contract::OP_CONFIGURE) {
            let call = decoded::<client::ConfigureEndpoint>(frame)?;
            Some(Self::Configure {
                configuration: value(call.configuration)?,
            })
        } else if is(contract::OP_RUN_COMMAND) {
            let call = decoded::<client::RunCommandEndpoint>(frame)?;
            Some(Self::Command { id: call.id })
        } else if is(contract::OP_DRAIN_TEXT) {
            decoded::<client::DrainTextEndpoint>(frame).map(|()| Self::DrainText)
        } else if is(contract::OP_REPORT_STATUS) {
            let call = decoded::<client::ReportStatusEndpoint>(frame)?;
            Some(Self::ReportStatus {
                status: from_status(call.status),
            })
        } else if is(contract::OP_ACTIVATE_COMPOSER) {
            let call = decoded::<client::ActivateComposerEndpoint>(frame)?;
            Some(Self::ActivateComposer {
                document: std::sync::Arc::new(call.document.into()),
            })
        } else {
            Self::decode_interaction(operation, frame)
                .or_else(|| Self::decode_visual(operation, frame))
        }
    }

    /// The calls about visuals.
    fn decode_visual(operation: &str, frame: &[u8]) -> Option<Self> {
        let is = |endpoint: bmux_plugin_sdk::OperationId| operation == endpoint.as_str();
        if is(contract::OP_RENDER_VISUAL) {
            let call = decoded::<client::RenderVisualEndpoint>(frame)?;
            Some(Self::RenderVisual(std::sync::Arc::new(
                visual::from_request(call.request)?,
            )))
        } else if is(contract::OP_VISUAL_ARTIFACT) {
            let call = decoded::<client::VisualArtifactEndpoint>(frame)?;
            let (adapter, chunk) = visual::from_artifact(call.request);
            Some(Self::VisualArtifact {
                adapter,
                chunk: std::sync::Arc::new(chunk),
            })
        } else if is(contract::OP_VISUAL_EVENT) {
            let call = decoded::<client::VisualEventEndpoint>(frame)?.request;
            Some(Self::VisualEvent(std::sync::Arc::new(
                visual::VisualEvent {
                    identity: call.identity,
                    event: call.event.into(),
                    bindings: from_bindings(call.bindings),
                    input_only: call.input_only,
                },
            )))
        } else if is(contract::OP_VISUAL_VIEWPORT) {
            let call = decoded::<client::VisualViewportEndpoint>(frame)?.request;
            Some(Self::VisualViewport(std::sync::Arc::new(
                visual::VisualViewport {
                    adapter: call.adapter,
                    invocation_id: call.invocation_id,
                    schema: call.schema,
                    columns: call.columns,
                    rows: call.rows,
                },
            )))
        } else {
            None
        }
    }

    /// The calls about a durable interaction.
    fn decode_interaction(operation: &str, frame: &[u8]) -> Option<Self> {
        let is = |endpoint: bmux_plugin_sdk::OperationId| operation == endpoint.as_str();
        if is(contract::OP_OPEN_INTERACTION) {
            let call = decoded::<client::OpenInteractionEndpoint>(frame)?.request;
            Some(Self::OpenInteraction {
                kind: call.kind,
                snapshot: call.snapshot,
            })
        } else if is(contract::OP_SHOW_INTERACTION) {
            let call = decoded::<client::ShowInteractionEndpoint>(frame)?.request;
            Some(Self::ShowInteraction {
                resource: call.resource.into_inner(),
                snapshot: call.snapshot,
            })
        } else if is(contract::OP_TAKE_INTERACTION_INPUT) {
            let call = decoded::<client::TakeInteractionInputEndpoint>(frame)?;
            Some(Self::TakeInteractionInput {
                resource: call.resource.into_inner(),
            })
        } else {
            None
        }
    }
}

fn status(status: &PluginTuiSessionStatus) -> contract::SessionStatus {
    contract::SessionStatus {
        title: status.title.clone(),
        state: match &status.state {
            PluginTuiSessionState::Idle => contract::SessionState::Idle,
            PluginTuiSessionState::Working => contract::SessionState::Working,
            PluginTuiSessionState::Waiting { reason } => {
                contract::SessionState::Waiting(reason.clone())
            }
            PluginTuiSessionState::Failed { reason } => {
                contract::SessionState::Failed(reason.clone())
            }
        },
    }
}

fn from_status(status: contract::SessionStatus) -> PluginTuiSessionStatus {
    PluginTuiSessionStatus {
        title: status.title,
        state: match status.state {
            contract::SessionState::Idle => PluginTuiSessionState::Idle,
            contract::SessionState::Working => PluginTuiSessionState::Working,
            contract::SessionState::Waiting(reason) => PluginTuiSessionState::Waiting { reason },
            contract::SessionState::Failed(reason) => PluginTuiSessionState::Failed { reason },
        },
    }
}

/// A report within its bound. Both sides check it: neither trusts the other's.
fn status_report(output: Vec<u8>, leave: Vec<u8>) -> PluginResult<contract::StatusReport> {
    if output.len().max(leave.len()) > MAX_STATUS_REPORT_BYTES {
        return Err(PluginCommandError::failed(
            "frontend status report exceeds budget",
        ));
    }
    Ok(contract::StatusReport { output, leave })
}

/// Messages within the bounds. Both sides apply them: neither trusts the other's.
fn bounded(mut messages: Vec<String>) -> Vec<String> {
    keep_latest(&mut messages);
    for message in &mut messages {
        message.truncate(message.floor_char_boundary(MAX_MESSAGE_BYTES));
    }
    messages
}

fn projection(projection: &Projection) -> PluginResult<contract::Projection> {
    let scene::Packed {
        scene,
        styles,
        cells,
    } = scene::pack(&projection.scene);
    Ok(contract::Projection {
        action: json(&projection.action)?,
        resource: projection.resource.into(),
        revision: projection.revision,
        scene: json(&scene)?,
        styles: json(&styles)?,
        cells,
        logical_height: projection.logical_height,
        focused_rows: projection
            .focused_rows
            .as_ref()
            .map(|rows| contract::RowRange {
                start: rows.start,
                end: rows.end,
            }),
        field: projection.field.as_ref().map(json).transpose()?,
        page: projection.page.as_ref().map(json).transpose()?,
    })
}

fn from_projection(projection: contract::Projection) -> Option<Projection> {
    Some(Projection {
        action: value(projection.action)?,
        resource: projection.resource.into_inner(),
        revision: projection.revision,
        scene: scene::unpack(scene::Packed {
            scene: value(projection.scene)?,
            styles: value(projection.styles)?,
            cells: projection.cells,
        })?,
        logical_height: projection.logical_height,
        focused_rows: projection.focused_rows.map(|rows| rows.start..rows.end),
        field: match projection.field {
            Some(field) => Some(value(field)?),
            None => None,
        },
        page: match projection.page {
            Some(page) => Some(value(page)?),
            None => None,
        },
    })
}

fn declaration(descriptor: &Descriptor) -> PluginResult<contract::Descriptor> {
    Ok(contract::Descriptor {
        surfaces: descriptor.surfaces.clone(),
        interactions: descriptor.interactions.clone(),
        commands: descriptor.commands.clone(),
        actions: json(&descriptor.actions)?,
        reports_status: descriptor.reports_status,
        composer: descriptor.composer.clone(),
        visuals: descriptor
            .visuals
            .iter()
            .map(|(id, artifacts)| {
                let artifacts = artifacts.iter().map(visual::references).collect();
                (id.clone(), artifacts)
            })
            .collect(),
    })
}

fn from_declaration(declared: contract::Descriptor) -> Option<Descriptor> {
    Some(Descriptor {
        surfaces: declared.surfaces,
        interactions: declared.interactions,
        commands: declared.commands,
        actions: value(declared.actions)?,
        reports_status: declared.reports_status,
        composer: declared.composer,
        visuals: declared
            .visuals
            .into_iter()
            .map(|(id, artifacts)| {
                let artifacts = artifacts.into_iter().map(visual::from_references);
                (id, artifacts.collect())
            })
            .collect(),
    })
}

impl Response {
    /// The response frame answering `operation` with this response.
    ///
    /// # Errors
    /// Returns an error when this response does not answer `operation` or cannot be
    /// encoded.
    pub fn frame(&self, operation: &str) -> PluginResult<Vec<u8>> {
        let is = |endpoint: bmux_plugin_sdk::OperationId| operation == endpoint.as_str();
        match self {
            Self::Descriptor(descriptor) if is(contract::OP_DESCRIBE) => {
                endpoint_extension_response::<client::DescribeEndpoint>(&declaration(descriptor)?)
            }
            Self::Opened {
                resource,
                id,
                title,
            } if is(contract::OP_OPEN) || is(contract::OP_OPEN_INTERACTION) => {
                // Both answer `opened`; its frame is the same.
                endpoint_extension_response::<client::OpenEndpoint>(&contract::Opened {
                    resource: (*resource).into(),
                    id: id.clone(),
                    title: title.clone(),
                })
            }
            Self::InteractionInput(input) if is(contract::OP_TAKE_INTERACTION_INPUT) => {
                endpoint_extension_response::<client::TakeInteractionInputEndpoint>(
                    &input.as_ref().map(json).transpose()?,
                )
            }
            Self::Projection(value) if is(contract::OP_PREPARE) => {
                endpoint_extension_response::<client::PrepareEndpoint>(
                    &contract::Prepared::Projection(projection(value)?),
                )
            }
            Self::Applied if is(contract::OP_PREPARE) => {
                endpoint_extension_response::<client::PrepareEndpoint>(
                    &contract::Prepared::Unchanged,
                )
            }
            Self::Event(result) if is(contract::OP_INPUT) => {
                endpoint_extension_response::<client::InputEndpoint>(
                    &contract::InputOutcome::Event(contract::EventResult {
                        outcome: result.outcome.into(),
                        action: json(&result.action)?,
                    }),
                )
            }
            Self::Stale { revision } if is(contract::OP_INPUT) => {
                endpoint_extension_response::<client::InputEndpoint>(
                    &contract::InputOutcome::Stale(*revision),
                )
            }
            Self::Edit(result) if is(contract::OP_EDIT) => {
                endpoint_extension_response::<client::EditEndpoint>(&json(result)?)
            }
            Self::EditStatus(result) if is(contract::OP_EDIT_STATUS) => {
                endpoint_extension_response::<client::EditStatusEndpoint>(&json(result)?)
            }
            Self::Action(action) if is(contract::OP_EFFECTS) => {
                endpoint_extension_response::<client::EffectsEndpoint>(&json(action)?)
            }
            Self::Action(action) if is(contract::OP_PAGE_MESSAGE) => {
                endpoint_extension_response::<client::PageMessageEndpoint>(&json(action)?)
            }
            Self::Text { text, messages } if is(contract::OP_DRAIN_TEXT) => {
                endpoint_extension_response::<client::DrainTextEndpoint>(&contract::Drained {
                    text: text.clone(),
                    messages: bounded(messages.clone()),
                })
            }
            Self::StatusReport { output, leave } if is(contract::OP_REPORT_STATUS) => {
                endpoint_extension_response::<client::ReportStatusEndpoint>(&status_report(
                    output.clone(),
                    leave.clone(),
                )?)
            }
            Self::ComposerActivations(activations) if is(contract::OP_ACTIVATE_COMPOSER) => {
                endpoint_extension_response::<client::ActivateComposerEndpoint>(
                    &activations
                        .iter()
                        .map(|(kind, activation)| (kind.clone(), activation.clone().into()))
                        .collect(),
                )
            }
            Self::Applied
                if is(contract::OP_UPDATE)
                    || is(contract::OP_SHOW_INTERACTION)
                    || is(contract::OP_NAVIGATION_FINISHED)
                    || is(contract::OP_CLOSE)
                    || is(contract::OP_CONFIGURE)
                    || is(contract::OP_RUN_COMMAND) =>
            {
                // Each of these operations answers `unit`; its frame is the same.
                endpoint_extension_response::<client::UpdateEndpoint>(&())
            }
            _ => self.visual_frame(operation),
        }
    }

    /// The answers about visuals, for `operation`.
    fn visual_frame(&self, operation: &str) -> PluginResult<Vec<u8>> {
        let is = |endpoint: bmux_plugin_sdk::OperationId| operation == endpoint.as_str();
        match self {
            Self::Visual(shown) if is(contract::OP_RENDER_VISUAL) => {
                endpoint_extension_response::<client::RenderVisualEndpoint>(
                    &shown.as_deref().map(visual::visual).transpose()?,
                )
            }
            Self::VisualArtifact(taken) if is(contract::OP_VISUAL_ARTIFACT) => {
                endpoint_extension_response::<client::VisualArtifactEndpoint>(
                    &visual::artifact_result(taken),
                )
            }
            Self::VisualEvent(outcome) if is(contract::OP_VISUAL_EVENT) => {
                endpoint_extension_response::<client::VisualEventEndpoint>(&visual::event_result(
                    outcome,
                )?)
            }
            Self::VisualViewport(input) if is(contract::OP_VISUAL_VIEWPORT) => {
                endpoint_extension_response::<client::VisualViewportEndpoint>(
                    &input.as_deref().map(json).transpose()?,
                )
            }
            _ => Err(PluginCommandError::failed(
                "frontend response does not answer its operation",
            )),
        }
    }

    /// Read the response frame answering `operation`.
    ///
    /// # Errors
    /// Returns an error when `frame` is not `operation`'s response frame or a payload does
    /// not read back.
    pub fn decode(operation: &str, frame: &[u8]) -> PluginResult<Self> {
        let is = |endpoint: bmux_plugin_sdk::OperationId| operation == endpoint.as_str();
        let invalid = || PluginCommandError::failed("invalid selected frontend response");
        if is(contract::OP_DESCRIBE) {
            let descriptor = answer::<client::DescribeEndpoint>(frame)?;
            Ok(Self::Descriptor(
                from_declaration(descriptor).ok_or_else(invalid)?,
            ))
        } else if is(contract::OP_OPEN) || is(contract::OP_OPEN_INTERACTION) {
            let opened = answer::<client::OpenEndpoint>(frame)?;
            Ok(Self::Opened {
                resource: opened.resource.into_inner(),
                id: opened.id,
                title: opened.title,
            })
        } else if is(contract::OP_TAKE_INTERACTION_INPUT) {
            Ok(Self::InteractionInput(
                answer::<client::TakeInteractionInputEndpoint>(frame)?
                    .map(read)
                    .transpose()?,
            ))
        } else if is(contract::OP_PREPARE) {
            Ok(match answer::<client::PrepareEndpoint>(frame)? {
                contract::Prepared::Projection(projection) => {
                    Self::Projection(Box::new(from_projection(projection).ok_or_else(invalid)?))
                }
                contract::Prepared::Unchanged => Self::Applied,
            })
        } else if is(contract::OP_INPUT) {
            Ok(match answer::<client::InputEndpoint>(frame)? {
                contract::InputOutcome::Event(result) => {
                    Self::Event(crate::tui::PluginTuiEventResult {
                        outcome: result.outcome.into(),
                        action: read(result.action)?,
                    })
                }
                contract::InputOutcome::Stale(revision) => Self::Stale { revision },
            })
        } else if is(contract::OP_EDIT) {
            Ok(Self::Edit(read(answer::<client::EditEndpoint>(frame)?)?))
        } else if is(contract::OP_EDIT_STATUS) {
            Ok(Self::EditStatus(read(
                answer::<client::EditStatusEndpoint>(frame)?,
            )?))
        } else if is(contract::OP_EFFECTS) {
            Ok(Self::Action(read(answer::<client::EffectsEndpoint>(
                frame,
            )?)?))
        } else if is(contract::OP_PAGE_MESSAGE) {
            Ok(Self::Action(read(answer::<client::PageMessageEndpoint>(
                frame,
            )?)?))
        } else if is(contract::OP_DRAIN_TEXT) {
            let drained = answer::<client::DrainTextEndpoint>(frame)?;
            Ok(Self::Text {
                text: drained.text,
                messages: bounded(drained.messages),
            })
        } else if is(contract::OP_REPORT_STATUS) {
            let report = answer::<client::ReportStatusEndpoint>(frame)?;
            let contract::StatusReport { output, leave } =
                status_report(report.output, report.leave)?;
            Ok(Self::StatusReport { output, leave })
        } else if is(contract::OP_ACTIVATE_COMPOSER) {
            let activations = answer::<client::ActivateComposerEndpoint>(frame)?;
            Ok(Self::ComposerActivations(
                activations
                    .into_iter()
                    .map(|(kind, activation)| (kind, activation.into()))
                    .collect(),
            ))
        } else if is(contract::OP_UPDATE)
            || is(contract::OP_SHOW_INTERACTION)
            || is(contract::OP_NAVIGATION_FINISHED)
            || is(contract::OP_CLOSE)
            || is(contract::OP_CONFIGURE)
            || is(contract::OP_RUN_COMMAND)
        {
            answer::<client::UpdateEndpoint>(frame).map(|()| Self::Applied)
        } else {
            Self::decode_visual(operation, frame)
        }
    }

    /// The answers about visuals.
    fn decode_visual(operation: &str, frame: &[u8]) -> PluginResult<Self> {
        let is = |endpoint: bmux_plugin_sdk::OperationId| operation == endpoint.as_str();
        let invalid = || PluginCommandError::failed("invalid selected frontend response");
        if is(contract::OP_RENDER_VISUAL) {
            Ok(Self::Visual(
                match answer::<client::RenderVisualEndpoint>(frame)? {
                    Some(shown) => Some(Box::new(visual::from_visual(shown).ok_or_else(invalid)?)),
                    None => None,
                },
            ))
        } else if is(contract::OP_VISUAL_ARTIFACT) {
            Ok(Self::VisualArtifact(visual::from_artifact_result(
                answer::<client::VisualArtifactEndpoint>(frame)?,
            )))
        } else if is(contract::OP_VISUAL_EVENT) {
            let outcome = answer::<client::VisualEventEndpoint>(frame)?;
            Ok(Self::VisualEvent(
                visual::from_event_result(outcome).ok_or_else(invalid)?,
            ))
        } else if is(contract::OP_VISUAL_VIEWPORT) {
            Ok(Self::VisualViewport(
                answer::<client::VisualViewportEndpoint>(frame)?
                    .map(read)
                    .transpose()?,
            ))
        } else {
            Err(invalid())
        }
    }
}
