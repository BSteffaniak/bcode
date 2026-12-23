//! Points the coding tools installed on this device at the broker, through their own settings.
//!
//! The tools then work the same whether Bcode or the user starts them. The settings name the
//! broker and a command that prints a short-lived token; they hold no credential.
use crate::{Failure, device::Device};
use serde_json::json;
use std::{
    io::Write as _,
    path::{Path, PathBuf},
};

/// Settings for one tool, ready to write.
pub struct Settings {
    file: PathBuf,
    contents: String,
}

fn text(path: &Path) -> Result<&str, Failure> {
    path.to_str().ok_or("unsupported_path")
}

/// Quote one word for a POSIX shell.
#[must_use]
pub fn quoted(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// The `bcode` a tool should run: this program, by its installed name when it has one, since the
/// file behind that name can move with an update.
///
/// # Errors
/// * The running program's path is unknown
pub fn program() -> Result<PathBuf, Failure> {
    let name = if cfg!(windows) { "bcode.exe" } else { "bcode" };
    let running = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|_| "bcode_program_unknown")?;
    let installed = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .map(|directory| directory.join(name))
        .find(|path| {
            path.is_absolute()
                && std::fs::canonicalize(path).is_ok_and(|resolved| resolved == running)
        });
    Ok(installed.unwrap_or(running))
}

/// Claude Code settings using `credential` through the broker.
///
/// # Errors
/// * A path cannot be written into the settings
pub fn claude(
    home: &Path,
    device: &Device,
    device_file: &Path,
    program: &Path,
    credential: &str,
) -> Result<Settings, Failure> {
    // Claude Code runs the helper through a shell.
    let helper = [
        text(program)?,
        "auth-broker",
        "token",
        "--device",
        text(device_file)?,
    ]
    .map(quoted)
    .join(" ");
    let settings = json!({
        "apiKeyHelper": helper,
        "env": { "ANTHROPIC_BASE_URL": device.relay_url(credential)? },
    });
    Ok(Settings {
        file: home.join("settings.json"),
        contents: serde_json::to_string_pretty(&settings).map_err(|_| "settings_invalid")? + "\n",
    })
}

/// Codex settings using `credential` through the broker.
///
/// # Errors
/// * A path cannot be written into the settings
pub fn codex(
    home: &Path,
    device: &Device,
    device_file: &Path,
    program: &Path,
    credential: &str,
) -> Result<Settings, Failure> {
    let settings = json!({
        "model_provider": "bcode-broker",
        "model_providers": { "bcode-broker": {
            "name": "Bcode auth broker",
            "base_url": format!("{}/v1", device.relay_url(credential)?),
            "wire_api": "responses",
            "requires_openai_auth": false,
            "supports_websockets": false,
            "auth": {
                "command": text(program)?,
                "args": ["auth-broker", "token", "--device", text(device_file)?],
                "timeout_ms": 45_000,
            },
        }},
    });
    Ok(Settings {
        file: home.join("config.toml"),
        contents: toml::to_string(&settings).map_err(|_| "settings_invalid")?,
    })
}

impl Settings {
    /// Whether writing would change nothing.
    fn present(&self) -> bool {
        std::fs::read(&self.file).is_ok_and(|current| current == self.contents.as_bytes())
    }

    /// Fail when the tool already has other settings, which are the user's to change.
    fn check(&self) -> Result<(), Failure> {
        if self.file.symlink_metadata().is_ok() && !self.present() {
            return Err("tool_already_has_settings");
        }
        Ok(())
    }

    fn write(&self) -> Result<(), Failure> {
        const FAILED: Failure = "settings_write_failed";
        if self.present() {
            return Ok(());
        }
        let parent = self.file.parent().ok_or(FAILED)?;
        std::fs::create_dir_all(parent).map_err(|_| FAILED)?;
        let options = bcode_confined_fs::OpenOptions::new()
            .write(true)
            .private(true)
            .creation(bcode_confined_fs::Creation::New);
        bcode_confined_fs::open_file_path(&self.file, options)
            .and_then(|mut file| file.write_all(self.contents.as_bytes()))
            .map_err(|_| FAILED)
    }
}

/// Write every tool's settings, or none when any tool already has its own.
///
/// # Errors
/// * A tool already has different settings
/// * A file cannot be written
pub fn apply(settings: &[Settings]) -> Result<(), Failure> {
    settings.iter().try_for_each(Settings::check)?;
    settings.iter().try_for_each(Settings::write)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_are_pointed_at_the_broker_without_replacing_their_settings() {
        let directory = tempfile::tempdir().expect("directory");
        let root = directory.path();
        let file = root.join("it's.json");
        let device = Device::create(&file, "https://broker.example", "vm-a").expect("device");
        let program = Path::new("/bin/bcode");
        let (claude_home, codex_home) = (root.join("claude"), root.join("codex"));
        let settings = || {
            [
                claude(&claude_home, &device, &file, program, "anthropic").expect("claude"),
                codex(&codex_home, &device, &file, program, "openai").expect("codex"),
            ]
        };
        apply(&settings()).expect("first");
        apply(&settings()).expect("repeating changes nothing");

        let written = std::fs::read(claude_home.join("settings.json")).expect("read");
        let written: serde_json::Value = serde_json::from_slice(&written).expect("json");
        assert_eq!(
            written["env"]["ANTHROPIC_BASE_URL"],
            "https://broker.example/v1/relay/anthropic"
        );
        let helper = written["apiKeyHelper"].as_str().expect("helper");
        assert!(helper.ends_with("it'\\''s.json'"), "{helper}");
        let written = std::fs::read_to_string(codex_home.join("config.toml")).expect("read");
        let written: toml::Value = toml::from_str(&written).expect("toml");
        let provider = &written["model_providers"]["bcode-broker"];
        assert_eq!(
            provider["base_url"].as_str(),
            Some("https://broker.example/v1/relay/openai/v1")
        );

        std::fs::remove_dir_all(&claude_home).expect("remove");
        std::fs::write(codex_home.join("config.toml"), "model = \"mine\"").expect("write");
        assert_eq!(apply(&settings()), Err("tool_already_has_settings"));
        assert!(
            !claude_home.exists(),
            "nothing is written when one is refused"
        );
    }
}
