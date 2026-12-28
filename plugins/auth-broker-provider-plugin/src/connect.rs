//! Points the coding tools installed on this device at the broker, through their own settings.
//!
//! The tools then work the same whether Bcode or the user starts them. The settings name the
//! broker and a command that prints a short-lived token; they hold no credential. The command's
//! `program` and `device_file` are written as given, so pass absolute paths.
use crate::{
    Failure,
    device::{Device, is_relay_url},
};
use serde_json::{Value, json};
use std::{
    fmt::Write as _,
    io::{ErrorKind, Write as _},
    path::{Path, PathBuf},
};

/// What Codex calls the broker.
const CODEX_PROVIDER: &str = "bcode-broker";
const CONFLICT: Failure = "tool_already_has_settings";
const WRITE_FAILED: Failure = "settings_write_failed";
const UNREADABLE: Failure = "tool_settings_unreadable";

/// Settings to add to one tool's own.
pub struct Settings {
    file: PathBuf,
    format: Format,
    added: Value,
}

#[derive(Clone, Copy)]
enum Format {
    Json,
    Toml,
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
/// `home` is Claude Code's settings directory, such as `~/.claude`.
///
/// # Errors
/// * A path cannot be written into the settings
/// * The name is not a valid credential name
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
        format: Format::Json,
        added: settings,
    })
}

/// Codex settings using `credential` through the broker.
///
/// `home` is Codex's settings directory, such as `~/.codex`.
///
/// # Errors
/// * A path cannot be written into the settings
/// * The name is not a valid credential name
pub fn codex(
    home: &Path,
    device: &Device,
    device_file: &Path,
    program: &Path,
    credential: &str,
) -> Result<Settings, Failure> {
    // One that is reached at a port of this device may be away for a while.
    let timeout = if device.is_local() { 600_000 } else { 45_000 };
    let settings = json!({
        "model_provider": CODEX_PROVIDER,
        "model_providers": { CODEX_PROVIDER: codex_provider(
            &json!(format!("{}/v1", device.relay_url(credential)?)),
            &json!(text(program)?),
            &json!(text(device_file)?),
            &json!(timeout),
        )},
    });
    Ok(Settings {
        file: home.join("config.toml"),
        format: Format::Toml,
        added: settings,
    })
}

fn codex_provider(address: &Value, program: &Value, device: &Value, timeout: &Value) -> Value {
    json!({
        "name": "Bcode auth broker",
        "base_url": address,
        "wire_api": "responses",
        "requires_openai_auth": false,
        "supports_websockets": false,
        "auth": {
            "command": program,
            "args": ["auth-broker", "token", "--device", device],
            "timeout_ms": timeout,
        },
    })
}

impl Format {
    fn parse(self, text: &str) -> Result<Value, Failure> {
        if text.trim().is_empty() {
            return Ok(json!({}));
        }
        match self {
            Self::Json => serde_json::from_str(text).ok(),
            Self::Toml => toml::from_str(text).ok(),
        }
        .ok_or(UNREADABLE)
    }
}

/// Add settings beside those that are there. One that is already set stays the user's.
fn merge(current: &mut Value, added: &Value) -> Result<(), Failure> {
    match (current, added) {
        (Value::Object(current), Value::Object(added)) => {
            for (name, added) in added {
                match current.get_mut(name) {
                    Some(current) => merge(current, added)?,
                    None => drop(current.insert(name.clone(), added.clone())),
                }
            }
            Ok(())
        }
        (current, added) if current == added => Ok(()),
        _ => Err(CONFLICT),
    }
}

/// Whether an earlier `connect` wrote this command that gets a token.
fn is_our_helper(helper: &Value) -> bool {
    (helper.as_str()).is_some_and(|helper| helper.contains("'auth-broker' 'token' '--device'"))
}

/// Whether an earlier `connect` wrote this provider, and nobody changed it.
fn is_our_provider(provider: &Value) -> bool {
    let auth = &provider["auth"];
    let address = provider["base_url"].as_str();
    address
        .and_then(|address| address.strip_suffix("/v1"))
        .is_some_and(is_relay_url)
        && *provider
            == codex_provider(
                &provider["base_url"],
                &auth["command"],
                &auth["args"][3],
                &auth["timeout_ms"],
            )
}

/// Settings as lines that can stand before any others, whatever tables follow.
fn toml_lines(added: &Value) -> Option<String> {
    let mut lines = String::new();
    for (name, value) in added.as_object()? {
        let nested = value.as_object().into_iter().flatten();
        let nested = nested.map(|(inner, value)| (format!("{name}.{inner}"), value));
        let single = (!value.is_object()).then(|| (name.clone(), value));
        for (name, value) in nested.chain(single) {
            let value = toml::Value::try_from(value).ok()?;
            writeln!(lines, "{name} = {value}").ok()?;
        }
    }
    Some(lines)
}

impl Settings {
    /// The text without what an earlier `connect` added, so that a broker with another address takes
    /// the place of the one before. What the user changed of it stays, and is a conflict then.
    fn without_earlier(&self, text: String) -> Result<String, Failure> {
        let mut current = self.format.parse(&text)?;
        match self.format {
            Format::Json => {
                if !current.get("apiKeyHelper").is_some_and(is_our_helper) {
                    return Ok(text);
                }
                if let Some(all) = current.as_object_mut() {
                    all.remove("apiKeyHelper");
                    let address = "ANTHROPIC_BASE_URL";
                    if let Some(env) = all.get_mut("env").and_then(Value::as_object_mut)
                        && (env.get(address).and_then(Value::as_str)).is_some_and(is_relay_url)
                    {
                        env.remove(address);
                    }
                }
                serde_json::to_string(&current).map_err(|_| "settings_invalid")
            }
            Format::Toml => {
                if !is_our_provider(&current["model_providers"][CODEX_PROVIDER]) {
                    return Ok(text);
                }
                let ours = [
                    format!("model_provider = \"{CODEX_PROVIDER}\""),
                    format!("model_providers.{CODEX_PROVIDER} = {{"),
                ];
                let kept = text
                    .split_inclusive('\n')
                    .filter(|line| !ours.iter().any(|ours| line.starts_with(ours.as_str())));
                let kept: String = kept.collect();
                Ok(kept.strip_prefix('\n').map(str::to_owned).unwrap_or(kept))
            }
        }
    }

    /// The file's new contents, or nothing when it has these settings already.
    fn planned(&self) -> Result<Option<String>, Failure> {
        let text = match std::fs::read_to_string(&self.file) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
            Err(_) => return Err(UNREADABLE),
        };
        let current = self.format.parse(&text)?;
        let mut same = current.clone();
        if merge(&mut same, &self.added).is_ok() && same == current {
            return Ok(None);
        }
        let text = self.without_earlier(text)?;
        let mut merged = self.format.parse(&text)?;
        merge(&mut merged, &self.added)?;
        // Something else manages a linked file.
        if self.file.is_symlink() {
            return Err(CONFLICT);
        }
        match self.format {
            Format::Json => serde_json::to_string_pretty(&merged)
                .map(|text| Some(text + "\n"))
                .map_err(|_| "settings_invalid"),
            Format::Toml => {
                // Text added in front leaves the user's own, with its comments, as it was.
                let text = toml_lines(&self.added).ok_or("settings_invalid")? + "\n" + &text;
                (self.format.parse(&text)? == merged)
                    .then_some(Some(text))
                    .ok_or(CONFLICT)
            }
        }
    }

    fn write(&self, contents: &str) -> Result<(), Failure> {
        let parent = self.file.parent().ok_or(WRITE_FAILED)?;
        bcode_confined_fs::create_private_dir_all(parent).map_err(|_| WRITE_FAILED)?;
        let staged = self.file.with_extension("bcode-new");
        let options = bcode_confined_fs::OpenOptions::new()
            .write(true)
            .private(true)
            .creation(bcode_confined_fs::Creation::New);
        let written = bcode_confined_fs::open_file_path(&staged, options)
            .and_then(|mut file| file.write_all(contents.as_bytes()))
            .and_then(|()| {
                std::fs::metadata(&self.file).map_or(Ok(()), |current| {
                    std::fs::set_permissions(&staged, current.permissions())
                })
            })
            .and_then(|()| std::fs::rename(&staged, &self.file));
        written.map_err(|_| {
            let _ = std::fs::remove_file(&staged);
            WRITE_FAILED
        })
    }
}

/// Add every tool's settings to its own, or none when any tool already has different ones.
///
/// # Errors
/// * A tool already has another value for one of the settings, or its settings are managed elsewhere
/// * A tool's settings cannot be read or written; a failed write leaves earlier tools' files changed
/// * A TOML settings file already has some, but not all, of the settings to add
pub fn apply(settings: &[Settings]) -> Result<(), Failure> {
    let planned: Vec<_> = settings
        .iter()
        .map(|settings| settings.planned().map(|contents| (settings, contents)))
        .collect::<Result<_, _>>()?;
    planned.iter().try_for_each(|(settings, contents)| {
        contents
            .as_deref()
            .map_or(Ok(()), |contents| settings.write(contents))
    })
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
        let conflict = "model_provider = \"mine\"";
        std::fs::write(codex_home.join("config.toml"), conflict).expect("write");
        assert_eq!(apply(&settings()), Err("tool_already_has_settings"));
        assert!(
            !claude_home.exists(),
            "nothing is written when one is refused"
        );
    }

    #[test]
    fn a_broker_at_another_address_takes_the_place_of_the_one_before() {
        let directory = tempfile::tempdir().expect("directory");
        let root = directory.path();
        let program = Path::new("/bin/bcode");
        let (json, toml) = (root.join("settings.json"), root.join("config.toml"));
        let own = "# mine\nmodel = \"x\"\n\n[mcp_servers.one]\ncommand = \"y\"\n";
        std::fs::write(&toml, own).expect("write");
        std::fs::write(&json, r#"{"env": {"MINE": "1"}}"#).expect("write");
        for url in ["http://127.0.0.1:4000", "https://broker.example"] {
            let file = root.join("device.json");
            let _ = std::fs::remove_file(&file);
            let device = Device::create(&file, url, "vm-a").expect("device");
            apply(&[
                claude(root, &device, &file, program, "anthropic").expect("claude"),
                codex(root, &device, &file, program, "openai").expect("codex"),
            ])
            .expect("connected");
            let written = std::fs::read_to_string(&json).expect("read");
            let written: Value = serde_json::from_str(&written).expect("json");
            assert_eq!(
                written["env"],
                json!({ "MINE": "1", "ANTHROPIC_BASE_URL": format!("{url}/v1/relay/anthropic") })
            );
            let text = std::fs::read_to_string(&toml).expect("read");
            assert!(text.ends_with(own), "{text}");
            let written: toml::Value = toml::from_str(&text).expect("toml");
            assert_eq!(
                written["model_providers"]["bcode-broker"]["base_url"].as_str(),
                Some(&*format!("{url}/v1/relay/openai/v1"))
            );
        }
        // What the user made of it is theirs.
        let text = std::fs::read_to_string(&toml).expect("read");
        std::fs::write(
            &toml,
            text.replace(
                "model_provider = \"bcode-broker\"",
                "model_provider = \"mine\"",
            ),
        )
        .expect("write");
        let device = root.join("other.json");
        let other = Device::create(&device, "https://other.example", "vm-a").expect("device");
        let settings = codex(root, &other, &device, program, "openai").expect("codex");
        assert_eq!(apply(&[settings]), Err(CONFLICT));
        for (file, ours, mine) in [
            (
                &json,
                "https://broker.example/v1/relay/",
                "https://proxy.example/",
            ),
            (
                &toml,
                "https://broker.example/v1/relay/",
                "https://proxy.example/",
            ),
            (&toml, "\"responses\"", "\"chat\""),
        ] {
            let text = if *file == toml {
                text.clone()
            } else {
                std::fs::read_to_string(file).expect("read")
            };
            let changed = text.replace(ours, mine);
            assert_ne!(changed, text);
            std::fs::write(file, &changed).expect("write");
            let settings = if *file == toml {
                codex(root, &other, &device, program, "openai").expect("codex")
            } else {
                claude(root, &other, &device, program, "anthropic").expect("claude")
            };
            assert_eq!(apply(&[settings]), Err(CONFLICT), "{changed}");
            assert_eq!(std::fs::read_to_string(file).expect("read"), changed);
        }
    }

    #[test]
    fn settings_a_tool_already_has_stay_as_they_are() {
        let directory = tempfile::tempdir().expect("directory");
        let root = directory.path();
        let file = root.join("device.json");
        let device = Device::create(&file, "https://broker.example", "vm-a").expect("device");
        let program = Path::new("/bin/bcode");
        let settings = || {
            [
                claude(root, &device, &file, program, "anthropic").expect("claude"),
                codex(root, &device, &file, program, "openai").expect("codex"),
            ]
        };
        let (json, toml) = (root.join("settings.json"), root.join("config.toml"));
        let existing = "# >>> managed >>>\n[mcp_servers.computer]\ncommand = \"x\"\n\n\
                        [model_providers.mine]\nname = \"Mine\"\n# <<< managed <<<\n";
        let read = |path: &Path| std::fs::read_to_string(path).expect("read");
        std::fs::write(&toml, existing).expect("write");
        std::fs::write(&json, r#"{"model": "opus", "env": {"MINE": "1"}}"#).expect("write");
        apply(&settings()).expect("added");

        let (first_json, first_toml) = (read(&json), read(&toml));
        assert!(first_toml.ends_with(existing), "{first_toml}");
        let written: toml::Value = toml::from_str(&first_toml).expect("toml");
        assert_eq!(written["model_provider"].as_str(), Some("bcode-broker"));
        assert_eq!(
            written["model_providers"]["mine"]["name"].as_str(),
            Some("Mine")
        );
        let written: Value = serde_json::from_str(&first_json).expect("json");
        assert_eq!(written["model"], "opus");
        assert_eq!(written["env"]["MINE"], "1");
        assert!(written["env"]["ANTHROPIC_BASE_URL"].is_string());

        apply(&settings()).expect("repeating changes nothing");
        assert_eq!((read(&json), read(&toml)), (first_json, first_toml));

        std::fs::write(&toml, "not toml").expect("write");
        assert_eq!(apply(&settings()), Err(UNREADABLE));
    }
}
