//! Recognition adapters selected explicitly by configuration.
pub mod cloud;
pub mod local;
use crate::{Error, Result, config::Config, contracts::Recognizer};
/// Construct only the configured recognizer. Local failure never selects cloud.
///
/// # Errors
/// Returns invalid backend selection, missing models or credentials, unavailable
/// capabilities, and backend initialization errors.
///
/// # Panics
/// With the cloud backend, this function and the recognizer's `recognize` can
/// panic when called from within an async runtime.
pub fn recognizer(config: &Config) -> Result<Box<dyn Recognizer>> {
    match config.backend.as_str() {
        "local" => local::recognizer(config),
        "cloud" => cloud::recognizer(config),
        _ => Err(Error::Invalid("unknown recognition backend".into())),
    }
}

/// Remove configured hints that `recognizer` does not support. Returns what the user should be
/// told about it, once.
///
/// Dictation without a hint is more useful than none, but the user must learn that the setting
/// has no effect.
#[must_use]
pub fn drop_unsupported_hints(recognizer: &dyn Recognizer, config: &mut Config) -> Option<String> {
    if config.recognition.vocabulary.is_empty() || recognizer.supports_vocabulary() {
        return None;
    }
    config.recognition.vocabulary.clear();
    Some(format!(
        "the model {} does not support `vocabulary`; dictation works without it",
        model_name(config)
    ))
}

/// The configured model as one printable word: its file name, not its path.
fn model_name(config: &Config) -> String {
    let name = if config.backend == "cloud" {
        config.cloud_model.clone()
    } else {
        config
            .model_path
            .as_deref()
            .and_then(std::path::Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
    };
    name.unwrap_or_else(|| "in use".into())
        .replace(char::is_control, "?")
}
