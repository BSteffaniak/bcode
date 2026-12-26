//! Declarative standalone Vox configuration.
use crate::{
    Error, Result,
    contracts::{DeliveryMode, RecognitionOptions},
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
const BACKENDS: [&str; 2] = ["local", "cloud"];
const COMPUTE: [&str; 5] = ["cpu", "cpu-accel", "auto", "vulkan", "metal"];
const DELIVERY: [&str; 4] = ["typing", "clipboard", "stdout", "host"];
const DELIVERY_BACKENDS: [&str; 3] = ["auto", "wayland", "x11"];
/// User configuration. No credential values belong here.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Optional input device name/identifier.
    pub audio_device: Option<String>,
    /// Maximum capture duration, from 1 to 600.
    pub max_recording_seconds: u32,
    /// Local or explicitly selected cloud recognition.
    pub backend: String,
    /// Path to installed local model.
    pub model_path: Option<PathBuf>,
    /// Optional Silero VAD model for speech/noise discrimination.
    pub vad_model_path: Option<PathBuf>,
    /// cpu, cpu-accel, auto, vulkan or metal. GPU backends also need a build with them.
    pub compute: String,
    /// Recognition hints.
    pub recognition: RecognitionOptions,
    /// Explicit delivery mode.
    pub delivery: DeliveryMode,
    /// auto, wayland or x11.
    pub delivery_backend: String,
    /// Keep line breaks in stdout and clipboard delivery instead of flattening them to
    /// spaces. Typing delivery rejects text with line breaks when this is set.
    /// Host delivery and `vox transcribe` keep them regardless.
    pub multiline: bool,
    /// Optional cloud base URL; no credentials.
    pub cloud_url: Option<String>,
    /// Optional cloud model name.
    pub cloud_model: Option<String>,
    /// Environment variable containing cloud API key.
    pub cloud_key_env: String,
    /// Literal phrase replacements, single pass longest first.
    pub replacements: std::collections::BTreeMap<String, String>,
    /// Interpret spoken punctuation.
    pub spoken_punctuation: bool,
    /// Hold-to-talk binding (platform syntax). Vox does not register it with the OS.
    pub hold_shortcut: Option<String>,
    /// Toggle binding (platform syntax). Vox does not register it with the OS.
    pub toggle_shortcut: Option<String>,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            audio_device: None,
            max_recording_seconds: 120,
            backend: "local".into(),
            model_path: None,
            vad_model_path: None,
            compute: "cpu".into(),
            recognition: RecognitionOptions::default(),
            delivery: DeliveryMode::Typing,
            delivery_backend: "auto".into(),
            multiline: false,
            cloud_url: None,
            cloud_model: None,
            cloud_key_env: "VOX_API_KEY".into(),
            replacements: std::collections::BTreeMap::default(),
            spoken_punctuation: true,
            hold_shortcut: None,
            toggle_shortcut: None,
        }
    }
}
impl Config {
    /// Load an explicit TOML file. Missing files are errors, not silent defaults.
    ///
    /// # Errors
    /// Returns the errors of [`Self::read`] and [`Self::validate`].
    pub fn load(path: &Path) -> Result<Self> {
        let value = Self::read(path)?;
        value.validate()?;
        Ok(value)
    }
    /// Like [`Self::load`], without validation: for callers that replace settings and
    /// validate afterwards, because which settings are in use depends on the others.
    ///
    /// # Errors
    /// Returns [`Error::Configuration`] if the file cannot be read, is not a regular file,
    /// is larger than 1 MiB or is malformed. The message names settings and lines, never
    /// values.
    pub fn read(path: &Path) -> Result<Self> {
        use std::io::Read;
        const MAX_BYTES: u64 = 1_048_576;
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        let unreadable = |error: std::io::Error| {
            Error::Configuration(format!("cannot read the file: {}", error.kind()))
        };
        let file = options.open(path).map_err(unreadable)?;
        let metadata = file.metadata().map_err(unreadable)?;
        if !metadata.is_file() || metadata.len() > MAX_BYTES {
            return Err(Error::Configuration(
                "configuration must be a regular file of at most 1 MiB".into(),
            ));
        }
        let mut source = String::new();
        file.take(MAX_BYTES + 1)
            .read_to_string(&mut source)
            .map_err(unreadable)?;
        if u64::try_from(source.len()).unwrap_or(u64::MAX) > MAX_BYTES {
            return Err(Error::Configuration("configuration exceeds 1 MiB".into()));
        }
        toml::from_str(&source).map_err(|error| unparsable(&source, error.span()))
    }
    /// Validate resource bounds and the settings in use that have a fixed set of values.
    ///
    /// # Errors
    /// Returns one [`Error::Configuration`] that names each unknown value's setting with the
    /// allowed values, and recording limits out of range.
    pub fn validate(&self) -> Result<()> {
        let mut problems = Vec::new();
        if !(1..=600).contains(&self.max_recording_seconds) {
            problems.push("max_recording_seconds must be 1..600".to_owned());
        }
        problems.extend(self.unknown_values(true));
        if problems.is_empty() {
            Ok(())
        } else {
            Err(Error::Configuration(problems.join("; ")))
        }
    }
    /// Unknown values that [`Self::validate`] accepts, because the backend or delivery makes
    /// no use of their settings. Names each setting with the allowed values, never the value.
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        self.unknown_values(false)
            .map(|problem| format!("{problem} (not in use now)"))
            .collect()
    }
    fn unknown_values(&self, in_use: bool) -> impl Iterator<Item = String> {
        let types = matches!(
            self.delivery,
            DeliveryMode::Typing | DeliveryMode::Clipboard
        );
        [
            ("backend", &self.backend, BACKENDS.as_slice(), true),
            (
                "compute",
                &self.compute,
                COMPUTE.as_slice(),
                self.backend != "cloud",
            ),
            (
                "delivery_backend",
                &self.delivery_backend,
                DELIVERY_BACKENDS.as_slice(),
                types,
            ),
        ]
        .into_iter()
        .filter(move |(_, value, allowed, used)| {
            *used == in_use && !allowed.contains(&value.as_str())
        })
        .map(|(setting, _, allowed, _)| one_of(setting, allowed))
    }
}

fn one_of(setting: &str, allowed: &[&str]) -> String {
    format!("{setting} must be one of: {}", allowed.join(", "))
}

/// Describe a parse failure without the parser's own message, which quotes the file.
fn unparsable(source: &str, span: Option<std::ops::Range<usize>>) -> Error {
    if let Ok(table) = source.parse::<toml::Table>()
        && let Some(toml::Value::String(delivery)) = table.get("delivery")
        && !DELIVERY.contains(&delivery.as_str())
    {
        return Error::Configuration(one_of("delivery", &DELIVERY));
    }
    let before = span.and_then(|span| source.get(..span.start));
    Error::Configuration(before.map_or_else(
        || "the file is not a valid Vox configuration".into(),
        |before| {
            format!(
                "line {} is malformed, or has an unknown setting or a value of the wrong type",
                before.matches('\n').count() + 1
            )
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_failures_do_not_disclose_values() {
        for source in [
            "cloud_url = 123 # private-sentinel",
            "cloud_url = \"private-sentinel\"\nbackend = [",
        ] {
            let file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(file.path(), source).unwrap();
            let error = Config::load(file.path()).unwrap_err();
            assert!(!error.to_string().contains("private-sentinel"));
            assert!(!format!("{error:?}").contains("private-sentinel"));
        }
    }

    fn load(source: &str) -> Result<Config> {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), source).unwrap();
        Config::load(file.path())
    }

    #[test]
    fn unknown_values_are_all_named_with_the_allowed_ones_but_not_repeated() {
        let error = load("compute = 'gpu'\ndelivery_backend = 'mir'\nbackend = 'remote'\n")
            .unwrap_err()
            .to_string();
        for expected in [
            "backend must be one of: local, cloud",
            "compute must be one of: cpu, cpu-accel, auto, vulkan, metal",
            "delivery_backend must be one of: auto, wayland, x11",
        ] {
            assert!(error.contains(expected), "{error}");
        }
        assert!(!error.contains("gpu") && !error.contains("mir"), "{error}");
        let error = load("delivery = 'fax'\n").unwrap_err().to_string();
        assert!(error.contains("delivery must be one of: typing, clipboard, stdout, host"));
    }

    #[test]
    fn unknown_values_of_settings_without_use_are_only_warned_about() {
        let unused = "compute = 'gpu'\ndelivery_backend = 'mir'\nbackend = 'cloud'\n";
        for delivery in ["stdout", "host"] {
            let config = load(&format!("{unused}delivery = '{delivery}'\n")).unwrap();
            assert_eq!(
                config.warnings(),
                [
                    "compute must be one of: cpu, cpu-accel, auto, vulkan, metal (not in use now)",
                    "delivery_backend must be one of: auto, wayland, x11 (not in use now)",
                ]
            );
        }
        for delivery in ["typing", "clipboard"] {
            let error = load(&format!("{unused}delivery = '{delivery}'\n")).unwrap_err();
            assert_eq!(
                error.to_string(),
                "invalid configuration: delivery_backend must be one of: auto, wayland, x11"
            );
        }
        assert_eq!(Config::default().warnings(), [""; 0]);
    }

    #[test]
    fn every_allowed_delivery_parses() {
        for delivery in DELIVERY {
            load(&format!("delivery = '{delivery}'\n")).unwrap();
        }
    }

    #[test]
    fn a_misspelled_setting_is_located() {
        let error = load("compute = 'cpu'\n\nvocabulry = []\n")
            .unwrap_err()
            .to_string();
        assert!(error.contains("line 3"), "{error}");
    }

    #[test]
    fn the_example_file_is_valid() {
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/config.toml");
        let config = Config::load(&example).unwrap();
        assert_eq!(config.recognition.vocabulary, ["Bcode", "BMUX", "Vox"]);
        let model = config.model_path.unwrap();
        assert!(
            crate::models::catalog()
                .iter()
                .any(|entry| model.ends_with(entry.filename)),
            "the example names a model that `vox model install` cannot provide"
        );
    }

    #[test]
    fn oversized_and_non_regular_files_are_rejected() {
        let directory = tempfile::tempdir().unwrap();
        assert!(Config::load(directory.path()).is_err());
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(1_048_577).unwrap();
        assert!(Config::load(file.path()).is_err());
    }
}
