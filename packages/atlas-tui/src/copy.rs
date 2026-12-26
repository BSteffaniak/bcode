//! Copying text out of Atlas.
//!
//! The terminal's clipboard (OSC 52, [`bmux_tui::clipboard`]) reaches the clipboard of the
//! terminal the user sees, also across SSH, but carries at most
//! [`MAX_OSC52_TEXT`](bmux_tui::clipboard::MAX_OSC52_TEXT) bytes and some terminals ignore it.
//! When Atlas runs on the user's own desktop (no SSH session) the desktop clipboard
//! ([`bmux_clipboard`]) is written as well, which carries any size and works whatever the
//! terminal. Text neither can carry is saved to a private file whose path is reported.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use bcode_session_view_models::{TranscriptViewItem, TranscriptViewItemKind};
use bmux_tui::clipboard::MAX_OSC52_TEXT;

/// Which clipboards a copy writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Channels {
    /// The terminal's clipboard (OSC 52).
    pub terminal: bool,
    /// The desktop clipboard of the machine Atlas runs on.
    pub system: bool,
}

/// The clipboards `bytes` of text go to: the terminal's when it fits OSC 52, the desktop's
/// when Atlas runs locally (`local`).
#[must_use]
pub const fn channels(bytes: usize, local: bool) -> Channels {
    Channels {
        terminal: bytes <= MAX_OSC52_TEXT,
        system: local,
    }
}

/// Whether Atlas runs on the desktop the user sees (not inside an SSH session), judged from
/// `var`, an environment lookup.
#[must_use]
pub fn is_local(var: impl Fn(&str) -> Option<String>) -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .iter()
        .all(|name| var(name).is_none_or(|value| value.is_empty()))
}

/// How a copy ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Copied {
    /// On a clipboard: the terminal's (when the text fit OSC 52), the desktop's (when
    /// `system`), or both.
    Clipboard {
        /// Characters copied.
        characters: usize,
        /// Whether the desktop clipboard has it.
        system: bool,
    },
    /// Too large for the terminal's clipboard with no desktop clipboard: saved to `path`.
    Saved {
        /// Characters saved.
        characters: usize,
        /// The file.
        path: PathBuf,
    },
    /// Nothing could take it.
    Failed {
        /// Why.
        reason: String,
    },
}

impl Copied {
    /// The notice shown for it.
    #[must_use]
    pub fn notice(&self) -> String {
        match self {
            Self::Clipboard { characters, .. } => format!("copied {characters} characters"),
            Self::Saved { characters, path } => format!(
                "{characters} characters are too many for the terminal clipboard; saved to {}",
                path.display()
            ),
            Self::Failed { reason } => format!("copy failed: {reason}"),
        }
    }
}

/// Finish a copy of `text` that went to `channels`: `system` says whether the desktop
/// clipboard took it. Text no clipboard took is saved under `dir`.
#[must_use]
pub fn finish(text: &str, channels: Channels, system: bool, dir: &Path) -> Copied {
    let characters = text.chars().count();
    if channels.terminal || system {
        return Copied::Clipboard { characters, system };
    }
    match save(text, dir) {
        Ok(path) => Copied::Saved { characters, path },
        Err(error) => Copied::Failed {
            reason: error.to_string(),
        },
    }
}

/// Save `text` to this process's copy file under `dir`; each copy replaces the previous one.
/// On Unix a newly created file is readable by the user only.
///
/// # Errors
/// * The file cannot be created or written.
pub fn save(text: &str, dir: &Path) -> std::io::Result<PathBuf> {
    let path = dir.join(format!("bcode-atlas-copy-{}.txt", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    file.write_all(text.as_bytes())?;
    file.flush()?;
    Ok(path)
}

/// The whole text of a transcript item, as "copy item" copies it: a message's text, a tool's
/// output (its arguments while it has none).
///
/// `None` for other kinds of item (compaction and skill notes included) and when that text
/// is empty.
#[must_use]
pub fn item_text(item: &TranscriptViewItem) -> Option<String> {
    let text = match &item.kind {
        TranscriptViewItemKind::UserMessage { message }
        | TranscriptViewItemKind::AssistantMessage { message }
        | TranscriptViewItemKind::ReasoningMessage { message }
        | TranscriptViewItemKind::SystemMessage { message } => message.text.clone(),
        TranscriptViewItemKind::ToolInvocation { tool }
        | TranscriptViewItemKind::ToolRequest { tool } => tool
            .result_text
            .clone()
            .or_else(|| tool.arguments_json.clone())?,
        TranscriptViewItemKind::ToolContribution {
            invocation: Some(tool),
            ..
        } => tool
            .result_text
            .clone()
            .or_else(|| tool.arguments_json.clone())?,
        _ => return None,
    };
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_text_goes_to_the_terminal_and_large_text_only_to_the_desktop() {
        assert_eq!(
            channels(10, false),
            Channels {
                terminal: true,
                system: false
            }
        );
        assert_eq!(
            channels(MAX_OSC52_TEXT + 1, true),
            Channels {
                terminal: false,
                system: true
            }
        );
    }

    #[test]
    fn ssh_sessions_are_not_local() {
        assert!(is_local(|_| None));
        assert!(is_local(|_| Some(String::new())));
        assert!(!is_local(
            |name| (name == "SSH_TTY").then(|| "/dev/pts/1".to_owned())
        ));
    }

    #[test]
    fn text_no_clipboard_takes_is_saved_privately() {
        let dir = std::env::temp_dir().join(format!("atlas-copy-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let text = "x".repeat(MAX_OSC52_TEXT + 1);
        let remote = channels(text.len(), false);
        let Copied::Saved { characters, path } = finish(&text, remote, false, &dir) else {
            panic!("saved");
        };
        assert_eq!(characters, text.len());
        assert_eq!(std::fs::read_to_string(&path).expect("read"), text);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(matches!(
            finish("hi", channels(2, false), false, &dir),
            Copied::Clipboard {
                characters: 2,
                system: false
            }
        ));
        assert!(matches!(
            finish(&text, channels(text.len(), true), true, &dir),
            Copied::Clipboard { system: true, .. }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
