//! Opt-in client-local commands; never installed in a daemon service instance.

use bcode_plugin_sdk::tui::{PluginFrontendCommand, PluginTuiRegistry, keymap::KeymapAction};
use bcode_vox::{
    config::Config,
    contracts::{Action, DeliveryMode, Error, Status},
    runtime::Handle,
};
use std::{
    ffi::OsString,
    path::PathBuf,
    sync::{Arc, Mutex},
};

trait RuntimeControl: Send + Sync {
    fn action(&self, action: Action) -> bcode_vox::Result<()>;
    fn status(&self) -> Status;
    fn take_text(&self) -> Option<String>;
    fn shutdown(&self);
}

impl RuntimeControl for Handle {
    fn action(&self, action: Action) -> bcode_vox::Result<()> {
        Self::action(self, action).map(|_| ())
    }
    fn status(&self) -> Status {
        Self::status(self)
    }
    fn take_text(&self) -> Option<String> {
        self.take_final_text().map(|value| value.text)
    }
    fn shutdown(&self) {
        Self::shutdown(self);
    }
}

type Factory = dyn Fn(&Messages) -> Result<Box<dyn RuntimeControl>, String> + Send + Sync;

/// What the runtime's workers tell the user, until the host's next poll shows it.
#[derive(Clone, Default)]
struct Messages(Arc<Mutex<Vec<String>>>);

impl Messages {
    fn push(&self, message: &str) {
        let mut messages = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if messages.last().is_none_or(|last| last != message) {
            messages.push(message.to_owned());
        }
    }

    /// All messages as one, because the host shows only the latest.
    fn take(&self) -> Option<String> {
        let messages = std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        (!messages.is_empty()).then(|| format!("Vox: {}", messages.join("; ")))
    }
}

#[derive(Default)]
struct State {
    runtime: Option<Box<dyn RuntimeControl>>,
    closed: bool,
}

struct Shared {
    state: Mutex<State>,
    factory: Box<Factory>,
    messages: Messages,
}

#[derive(Clone, Copy)]
enum Command {
    Action(Action),
    Status,
}

struct FrontendCommand {
    shared: Arc<Shared>,
    command: Command,
}

fn safe_error(error: &Error) -> String {
    match error {
        Error::Configuration(_) => return format!("Vox: {error}"),
        Error::Busy => "Vox is busy",
        Error::Cancelled => "Vox operation cancelled",
        Error::NothingToRetry => "Vox has no text to retry",
        Error::Invalid(_) => "Vox refused invalid input",
        Error::Connection(_) => "Vox service or runtime directory is unsafe",
        Error::Unsupported(_) => "Vox local capability is unavailable",
        Error::Partial(_) | Error::Io(_) | Error::Backend(_) => {
            "Vox local operation failed; do not retry automatically"
        }
    }
    .into()
}

fn config_path(value: Option<OsString>) -> Result<PathBuf, String> {
    value
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "Set VOX_CONFIG to an explicit Vox configuration file".to_owned())
}

const fn host_config(mut config: Config) -> Config {
    // This frontend consumes literal final text; external sinks are never selected.
    config.delivery = DeliveryMode::Host;
    config
}

fn create_runtime(messages: &Messages) -> Result<Box<dyn RuntimeControl>, String> {
    let path = config_path(std::env::var_os("VOX_CONFIG"))?;
    let messages = messages.clone();
    bcode_vox::runtime::spawn_with(
        // Read again for each attempt after a failed one. The runtime validates it, once
        // delivery is the host's: that ignores `delivery_backend`.
        move || Config::read(&path).map(host_config),
        move |message| messages.push(message),
    )
    .map(|handle| Box::new(handle) as Box<dyn RuntimeControl>)
    .map_err(|error| safe_error(&error))
}

impl PluginFrontendCommand for FrontendCommand {
    fn invoke(&self) -> Result<(), String> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| "Vox frontend state unavailable".to_owned())?;
        if state.closed {
            return Err("Vox frontend has shut down".into());
        }
        // Observation, stop and cancel must not initialize adapters or read config.
        if state.runtime.is_none()
            && matches!(
                self.command,
                Command::Action(Action::Start | Action::Toggle)
            )
        {
            state.runtime = Some((self.shared.factory)(&self.shared.messages)?);
        }
        let Some(runtime) = &state.runtime else {
            return Ok(());
        };
        let result = match self.command {
            Command::Action(action) => runtime.action(action).map_err(|error| safe_error(&error)),
            Command::Status => match runtime.status() {
                Status::Failed { message } => Err(format!("Vox failed: {message}")),
                _ => Ok(()),
            },
        };
        drop(state);
        result
    }

    fn drain_text(&self) -> Result<Option<String>, String> {
        let state = self
            .shared
            .state
            .lock()
            .map_err(|_| "Vox frontend state unavailable".to_owned())?;
        if state.closed {
            return Ok(None);
        }
        // All five commands consume the same runtime slot, with no text copies,
        // per-command caches, retry queues, or transcript-bearing diagnostics.
        Ok(state
            .runtime
            .as_ref()
            .and_then(|runtime| runtime.take_text()))
    }

    fn drain_message(&self) -> Option<String> {
        self.shared.messages.take()
    }

    fn shutdown(&self) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.closed = true;
        if let Some(runtime) = state.runtime.take() {
            runtime.shutdown();
        }
    }
}

fn registry_with_factory(factory: Box<Factory>) -> PluginTuiRegistry {
    let shared = Arc::new(Shared {
        state: Mutex::new(State::default()),
        factory,
        messages: Messages::default(),
    });
    let mut registry = PluginTuiRegistry::default();
    for (name, command) in [
        ("start", Command::Action(Action::Start)),
        ("stop", Command::Action(Action::Stop)),
        ("toggle", Command::Action(Action::Toggle)),
        ("cancel", Command::Action(Action::Cancel)),
        ("status", Command::Status),
    ] {
        let id = format!("vox.{name}");
        registry.register_frontend_command(
            id.clone(),
            Arc::new(FrontendCommand {
                shared: shared.clone(),
                command,
            }),
        );
        registry.register_keymap_action(KeymapAction {
            id,
            scope: "chat".into(),
            description: format!("Vox: {name}"),
            // No surprise microphone shortcut; users bind the generic action IDs.
            defaults: Vec::new(),
        });
    }
    registry
}

/// Register five commands sharing one lazy, frontend-owned Host-delivery runtime.
///
/// Registration does not read configuration, create adapters, or start capture.
/// Only Start/Toggle initializes from the required `VOX_CONFIG` file. Models load on a
/// runtime worker while the invocation that triggers it already records. If loading fails,
/// `drain_message` returns the reason once, and the next Start/Toggle reads the
/// file and loads again. No standalone socket is claimed, but each runtime takes the
/// per-user capture lock: while another registry or process holds it,
/// initialization fails as busy. Hosts must poll `drain_text` and insert its literal
/// result once into the currently focused editor; never submit it automatically or
/// log it.
#[must_use]
pub fn tui_registry() -> PluginTuiRegistry {
    registry_with_factory(Box::new(create_runtime))
}

#[cfg(test)]
mod tests;
