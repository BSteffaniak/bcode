//! Secret-safe actionable error categories. Raw provider/process messages never cross the plugin boundary.
use bcode_recap::{
    composition::CompositionError, engine::EngineError, media::MediaError, process::ProcessError,
    source::SourceError,
};

/// Describe `error`. `host_code` is the model host's reason for refusing the latest call.
pub fn engine(error: EngineError, host_code: Option<&str>) -> String {
    match error {
        EngineError::Generation(error) => format!("recap_generation_paused: {error}"),
        EngineError::Source(error @ SourceError::Acquisition { .. }) => format!("recap_acquisition_failed: {error}"),
        EngineError::Source(SourceError::Process(error)) | EngineError::Media(MediaError::Process(error)) => process(&error),
        EngineError::Source(SourceError::Invalid(reason)) => format!("recap_source_invalid: {reason}; check video URL and transcript format"),
        EngineError::Source(_) => "recap_source_unavailable: check local video/transcript access or downloader configuration".into(),
        EngineError::Media(MediaError::Invalid(reason)) => format!("recap_media_invalid: {reason}; check video duration, tracks and extraction limits"),
        EngineError::Media(_) => "recap_media_unavailable: check media workspace access and metadata".into(),
        EngineError::Composition(CompositionError::Model(bcode_recap::model::ModelError::Unavailable)) => model_unavailable(host_code),
        EngineError::Composition(CompositionError::Model(bcode_recap::model::ModelError::TimedOut)) => format!("recap_model_timeout: the model did not answer within {} seconds; nobody cancelled it. Finished calls are saved; resume the generation with retry_uncertain=true to repeat this one, which may be billed again", crate::model::REQUEST_SECONDS),
        EngineError::Composition(CompositionError::Model(error)) => format!("recap_model_failed: {error}; check admitted profile and structured/image capabilities"),
        EngineError::Composition(CompositionError::Invalid(reason)) => format!("recap_grounding_invalid: {reason}; model output must reference actual evidence/assets"),
        EngineError::Composition(CompositionError::Limit { resource, actual, limit }) => format!("recap_composition_limit: {resource}: {actual} required, {limit} configured"),
        EngineError::Composition(CompositionError::Budget) => "recap_context_budget: source evidence exceeds configured composition limits".into(),
        EngineError::Composition(_) => "recap_output_invalid: model editorial content failed document validation".into(),
        EngineError::Contract(_) => "recap_storage_contract: check existing document revision, locks and asset confinement".into(),
        EngineError::Export(_) => "recap_export_invalid: document/media cannot be exported within offline limits".into(),
        EngineError::Io(_) => "recap_storage_io: check owned store access; inspect before retrying writes".into(),
        error @ EngineError::MissingPicture { .. } => format!("recap_picture_missing: {error}"),
        EngineError::Cancelled => "recap_cancelled: operation cancelled; inspect retained artifacts before retrying".into(),
        EngineError::Invalid(reason) => format!("recap_operation_invalid: {reason}"),
    }
}
/// Only known codes are explained; the host's text never crosses the plugin boundary.
fn model_unavailable(host_code: Option<&str>) -> String {
    let cause = match host_code {
        Some("model_host_not_admitted") => {
            "the model host does not admit this plugin; check its model_host declaration and restart the daemon"
        }
        Some("model_profile_missing") => "the admitted model_profile is not configured",
        Some("model_profile_incomplete") => {
            "the admitted model profile lacks a provider or a model_id; set both, because recap never uses a provider's default model"
        }
        Some("image_input_not_guaranteed") => {
            "the model of the admitted profile does not guarantee image input; select one that accepts images"
        }
        Some("structured_output_not_guaranteed") => {
            "the model of the admitted profile does not guarantee strict JSON-schema output; select one that does"
        }
        Some("tool_capabilities_unavailable") => {
            "the capabilities of the admitted profile's model could not be determined; check that its provider is available"
        }
        Some("model_unavailable" | "provider_unavailable") => {
            "the model of the admitted profile could not be resolved; check that its provider is reachable and offers the model"
        }
        Some("fixed_model_resolution_mismatch") => {
            "the provider of the admitted profile does not offer its configured model"
        }
        Some("start_failed_no_retry") => {
            "the provider of the admitted profile could not start the request; check that it is running and reachable"
        }
        Some("provider_stream_failed") => {
            "the response of the admitted profile's provider broke off; check its connection"
        }
        Some("start_envelope_rejected") => {
            "the model host rejected the request; its model_host declaration must allow a max_scope_seconds of at least 120, and the daemon must not be shutting down"
        }
        Some(code) if code == "auth_unavailable" || code.starts_with("custody_") => {
            "the credentials of the admitted profile are unavailable; sign in again or check its auth profile"
        }
        _ => {
            "the model host could not complete the request; check the admitted profile, its provider and the daemon log"
        }
    };
    format!("recap_model_unavailable: {cause}")
}
fn process(error: &ProcessError) -> String {
    match error {
        ProcessError::AdmissionDenied => "recap_process_denied: explicitly enable the required process executable and allow its read/write/network resources".into(),
        ProcessError::Io(error) if error.kind() == std::io::ErrorKind::NotFound => "recap_executable_missing: install/configure ffprobe and ffmpeg (yt-dlp for URLs) in the daemon execution environment".into(),
        ProcessError::Io(_) => "recap_process_io: executable could not start or its streams could not be read".into(),
        ProcessError::Cancelled => "recap_process_cancelled: media work cancelled".into(),
        ProcessError::Timeout => "recap_process_timeout: media operation exceeded its deadline".into(),
        ProcessError::OutputLimit => "recap_process_output: structured media output is too large to parse safely".into(),
        ProcessError::FileLimit => "recap_process_file_limit: download exceeded the explicitly configured file limit".into(),
        ProcessError::InvalidWorkspace => "recap_process_workspace: media executable produced an invalid workspace".into(),
        ProcessError::Failed(code) => format!("recap_process_failed: media executable exited with code {code:?}; validate source format and executable availability"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_unavailable_model_is_explained_by_the_known_host_code() {
        let message = |code| {
            super::engine(
                bcode_recap::engine::EngineError::Composition(
                    bcode_recap::composition::CompositionError::Model(
                        bcode_recap::model::ModelError::Unavailable,
                    ),
                ),
                code,
            )
        };
        assert!(message(None).starts_with("recap_model_unavailable:"));
        assert!(message(None).contains("could not complete the request"));
        for (code, cause) in [
            ("model_profile_incomplete", "model_id"),
            ("image_input_not_guaranteed", "image input"),
            ("structured_output_not_guaranteed", "JSON-schema"),
            ("custody_unavailable", "credentials"),
            ("model_unavailable", "could not be resolved"),
            ("start_failed_no_retry", "could not start"),
            ("provider_stream_failed", "broke off"),
            ("start_envelope_rejected", "max_scope_seconds"),
        ] {
            assert!(message(Some(code)).starts_with("recap_model_unavailable:"));
            assert!(message(Some(code)).contains(cause), "{code}");
        }
        assert!(!message(Some("PRIVATE")).contains("PRIVATE"));
    }

    #[test]
    fn diagnostics_omit_untrusted_io_and_json_details() {
        let error = bcode_recap::engine::EngineError::Io(std::io::Error::other(
            "PRIVATE_TOKEN /secret/path",
        ));
        let diagnostic = super::engine(error, None);
        assert!(diagnostic.starts_with("recap_storage_io:"));
        assert!(!diagnostic.contains("PRIVATE_TOKEN"));
        assert!(!diagnostic.contains("/secret"));
        let missing = bcode_recap::engine::EngineError::Media(
            bcode_recap::media::MediaError::Process(bcode_recap::process::ProcessError::Io(
                std::io::Error::from(std::io::ErrorKind::NotFound),
            )),
        );
        assert!(super::engine(missing, None).starts_with("recap_executable_missing:"));
    }
}
