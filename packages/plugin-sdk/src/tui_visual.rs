//! Portable visual contracts owned by the plugin model layer, and the frames of their
//! service contract, `tui-visual-adapter/v1` ([`contract`]).

pub use bcode_plugin_models::tui_visual::{
    Disclosure, FactValue, LEGACY_TUI_VISUAL_CONTEXT_VERSION, MAX_SERIALIZED_TUI_VISUAL_ROWS,
    MAX_SERIALIZED_TUI_VISUAL_SPANS, MAX_SERIALIZED_TUI_VISUAL_TEXT_BYTES,
    MAX_TUI_VISUAL_PAGE_HTML_BYTES, MAX_TUI_VISUAL_PRESENTATION_ENTRIES,
    MAX_TUI_VISUAL_SECTION_LABEL_BYTES, MAX_TUI_VISUAL_SECTION_NAME_BYTES,
    MAX_TUI_VISUAL_SECTION_ROWS, MAX_TUI_VISUAL_SECTIONS, MAX_TUI_VISUAL_SUMMARY_BYTES,
    MAX_TUI_VISUAL_TARGET_BYTES, MIN_TUI_VISUAL_ADAPTER_CONTRACT_VERSION,
    PLUGIN_TUI_VISUAL_CONTEXT_VERSION, Preview, PreviewKeep, RenderTuiVisualPresentedResponse,
    RenderTuiVisualRequest, RenderTuiVisualResponse, ResolvedSection, SerializedTuiArtifactChunk,
    SerializedTuiArtifactChunkRequest, SerializedTuiColor, SerializedTuiModifier, SerializedTuiRow,
    SerializedTuiSection, SerializedTuiSpan, SerializedTuiStyleRole, SerializedTuiToolPresentation,
    SerializedTuiVisualContext, TUI_VISUAL_ADAPTER_CONTRACT_VERSION, TUI_VISUAL_PAGE_VERSION,
    TUI_VISUAL_TOOL_PRESENTATION_VERSION, TuiVisualAnchor, TuiVisualPresentation,
    TuiVisualSourceRange, TuiVisualStreamingLive, bounded_line, bounded_optional_line, bpdl,
    contract, valid_section_name, validate_tool_sections, validate_visual_anchors,
};

use contract::client::{
    ArtifactChunkEndpoint, ArtifactChunkRequest, RenderEndpoint, RenderRequest,
};

use crate::{ServiceRequest, ServiceResponse};

/// The `render` invocation carrying `request`.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn render_request(request: &RenderTuiVisualRequest) -> bmux_plugin_sdk::Result<ServiceRequest> {
    crate::endpoint_request::<RenderEndpoint>(&RenderRequest {
        request: request.clone().into(),
    })
}

/// Read a `render` response frame into the presented response; it is not validated.
///
/// # Errors
///
/// Returns an error when `payload` is not the response frame or its embedded page does not
/// read back.
pub fn decode_render_response(payload: &[u8]) -> Result<RenderTuiVisualPresentedResponse, String> {
    crate::decode_endpoint_response_payload::<RenderEndpoint>(payload)
        .map_err(|error| error.to_string())?
        .try_into()
}

/// Read a `render` invocation, for an adapter answering it.
///
/// # Errors
///
/// Returns the `unsupported_interface`, `unsupported_operation` or `invalid_request`
/// response to answer with.
pub fn decode_render(request: &ServiceRequest) -> Result<RenderTuiVisualRequest, ServiceResponse> {
    crate::decode_endpoint_request::<RenderEndpoint>(request).map(|call| call.request.into())
}

/// Answer a `render` with its response frame.
#[must_use]
pub fn render_response(response: impl Into<RenderTuiVisualPresentedResponse>) -> ServiceResponse {
    crate::endpoint_response::<RenderEndpoint>(&response.into().into())
}

/// The `artifact-chunk` invocation carrying `request`.
///
/// # Errors
///
/// Returns an error when the request cannot be encoded.
pub fn artifact_chunk_request(
    request: &SerializedTuiArtifactChunkRequest,
) -> bmux_plugin_sdk::Result<ServiceRequest> {
    crate::endpoint_request::<ArtifactChunkEndpoint>(&ArtifactChunkRequest {
        request: request.clone().into(),
    })
}

/// Read an `artifact-chunk` invocation, for an adapter receiving it.
///
/// # Errors
///
/// Returns the `unsupported_interface`, `unsupported_operation` or `invalid_request`
/// response to answer with, including for chunk bytes that are not base64.
pub fn decode_artifact_chunk(
    request: &ServiceRequest,
) -> Result<SerializedTuiArtifactChunkRequest, ServiceResponse> {
    crate::decode_endpoint_request::<ArtifactChunkEndpoint>(request)?
        .request
        .try_into()
        .map_err(|error: String| ServiceResponse::error("invalid_request", error))
}

/// Acknowledge an `artifact-chunk` with its response frame.
#[must_use]
pub fn artifact_chunk_accepted() -> ServiceResponse {
    crate::endpoint_response::<ArtifactChunkEndpoint>(&())
}

/// The adapter contract a plugin serving visual adapters declares in its registrations.
#[must_use]
pub const fn service_contract() -> crate::definition::ProductServiceContract {
    crate::definition::ProductServiceContract::new(
        contract::INTERFACE_ID,
        contract::SERVICE_CONTRACT,
        bpdl::SERVICE_PACKAGES,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> RenderTuiVisualRequest {
        RenderTuiVisualRequest {
            version: TUI_VISUAL_ADAPTER_CONTRACT_VERSION,
            adapter_id: "adapter".into(),
            invocation_id: "call".into(),
            schema: "example".into(),
            schema_version: 1,
            payload: serde_json::json!({"x": 1}),
            context: SerializedTuiVisualContext {
                width: 80,
                diff_layout: "unified".into(),
                working_directory: Some("/work".into()),
                theme_fingerprint: 7,
                context_version: PLUGIN_TUI_VISUAL_CONTEXT_VERSION,
                presentation: None,
                streaming_live: Some(TuiVisualStreamingLive::Source),
            },
        }
    }

    #[test]
    fn render_and_artifact_frames_round_trip() {
        let call = render_request(&request()).unwrap();
        assert_eq!(call.interface_id, contract::INTERFACE_ID_STR);
        assert_eq!(decode_render(&call).unwrap(), request());
        let response = RenderTuiVisualResponse {
            version: TUI_VISUAL_ADAPTER_CONTRACT_VERSION,
            render_mode: "inline".into(),
            title: Some("t".into()),
            timeout_ms: Some(5),
            rows: vec![SerializedTuiRow {
                spans: vec![SerializedTuiSpan {
                    text: "row".into(),
                    role: Some(SerializedTuiStyleRole::DiffAdded),
                    foreground: SerializedTuiColor::LightCyan,
                    modifiers: vec![SerializedTuiModifier::Italic],
                }],
            }],
            anchors: vec![TuiVisualAnchor {
                key: "k".into(),
                row: 0,
                source: Some(TuiVisualSourceRange {
                    identity: "i".into(),
                    start: 1,
                    end: 2,
                }),
            }],
        };
        let answered = render_response(response.clone());
        assert_eq!(
            decode_render_response(&answered.payload).unwrap(),
            RenderTuiVisualPresentedResponse::from(response)
        );
        let chunk = SerializedTuiArtifactChunkRequest {
            version: 1,
            adapter_id: "adapter".into(),
            chunk: SerializedTuiArtifactChunk {
                tool_call_id: "call".into(),
                artifact_id: "a".into(),
                reference_key: "r".into(),
                producer_plugin_id: "p".into(),
                schema: "s".into(),
                schema_version: 1,
                content_type: None,
                offset: 0,
                total_bytes: 3,
                revision: 1,
                finalized: true,
                bytes: vec![0, 255, 7],
            },
        };
        let call = artifact_chunk_request(&chunk).unwrap();
        assert_eq!(decode_artifact_chunk(&call).unwrap(), chunk);
        assert!(decode_render(&call).is_err());
    }
}
