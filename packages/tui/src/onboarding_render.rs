//! Rendering of the setup steps.

use std::collections::BTreeMap;

use bcode_settings::{SettingsDbHealth, SetupSectionId, SetupSectionStatus};
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::PaintCx;
use bmux_tui::prelude::Line;

use super::keymap::BmuxKeyMap;
use super::onboarding::{OnboardingShell, setup_section_story, setup_section_title};
use super::quick_onboarding::{paint_rows, scroll_start, wrapped_rows};
use super::setup_steps::{SetupResult, accounts, permission_label};
use super::theme::PresentedTheme;

/// What each step is set to now.
pub type StepValues = BTreeMap<SetupSectionId, String>;

/// Read what each step is set to. Accounts and models are names, never credentials.
#[must_use]
pub fn step_values(config: &bcode_config::BcodeConfig, choices: SetupResult) -> StepValues {
    let selection = config.resolved_model_selection();
    let preference = config.execution.default_selection.as_ref();
    let accounts = accounts(config);
    let account = selection.auth_profile.clone().or_else(|| {
        let first = accounts.first()?;
        Some(match accounts.len() {
            1 => first.clone(),
            count => format!("{count} accounts"),
        })
    });
    BTreeMap::from([
        (
            SetupSectionId::Providers,
            account.unwrap_or_else(|| "none yet".to_owned()),
        ),
        (
            SetupSectionId::Models,
            preference
                .map(|preference| preference.model_id.clone())
                .or(selection.model_id)
                .unwrap_or_else(|| "none yet".to_owned()),
        ),
        (
            SetupSectionId::Permissions,
            permission_label(choices.permission_mode).to_owned(),
        ),
        (SetupSectionId::Theme, config.tui.theme.name.clone()),
        (SetupSectionId::Imports, "optional".to_owned()),
    ])
}

/// Where the steps were painted: the pointer reaches what is visible and nothing else.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepArea {
    area: Rect,
    /// The step of each painted row.
    rows: Vec<usize>,
}

impl StepArea {
    /// The step at a position.
    #[must_use]
    pub fn step_at(&self, position: Point) -> Option<usize> {
        self.area
            .contains(position)
            .then(|| {
                self.rows
                    .get(usize::from(position.y - self.area.y))
                    .copied()
            })
            .flatten()
    }
}

/// Paint the steps with the message, the explanation and the keys, and tell where they are.
///
/// In a small window the explanation goes first, then the keys except the main ones. The
/// focused step stays visible. Without room for it there is only a request to resize.
pub fn render_onboarding(
    shell: &OnboardingShell,
    values: &StepValues,
    frame: &mut PaintCx<'_, '_>,
    health: &SettingsDbHealth,
    theme: &PresentedTheme,
    keymap: &BmuxKeyMap,
) -> StepArea {
    let (width, height) = (frame.area().width, usize::from(frame.area().height));
    let key = |action| keymap.hint("onboarding", action);
    let mut header = wrapped_rows("Set up Bcode", width, theme.focused);
    if let Some(message) = shell.status_message() {
        header.extend(wrapped_rows(message, width, theme.warning));
    }
    if !matches!(health, SettingsDbHealth::Available) {
        header.extend(wrapped_rows(
            &bcode_settings::settings_degraded_panel(health).message,
            width,
            theme.warning,
        ));
    }
    let (steps, focus) = step_rows(shell, values, width, theme);
    let story = wrapped_rows(
        setup_section_story(shell.focused_section()),
        width,
        theme.text,
    );
    // The start itself cannot be skipped.
    let skip = if shell.focused_section() == SetupSectionId::Launch {
        String::new()
    } else {
        format!(" • {}: skip", key("tui.onboarding.skip"))
    };
    let main_keys = wrapped_rows(
        &format!(
            "{}: open{skip} • {}: close",
            key("tui.control.submit"),
            key("tui.control.cancel")
        ),
        width,
        theme.focused,
    );
    let more_keys = wrapped_rows(
        &format!(
            "{}, {}: choose • {}: contexts • {}: configuration file",
            key("tui.control.up"),
            key("tui.control.down"),
            key("tui.onboarding.contexts"),
            key("tui.onboarding.apply")
        ),
        width,
        theme.muted,
    );
    // A long message gives way to the focused step and the keys; both together need room.
    let room = height.saturating_sub(focus.len() + main_keys.len());
    if width == 0 || room == 0 {
        let hint = format!("Resize to continue • {}: close", key("tui.control.cancel"));
        paint_rows(frame, 0, &wrapped_rows(&hint, width, theme.text));
        return StepArea::default();
    }
    header.truncate(room);
    let mut footer = Vec::new();
    let mut free = height - header.len() - main_keys.len();
    if free >= steps.len() + more_keys.len() {
        free -= more_keys.len();
        footer.extend(more_keys);
    }
    if free > steps.len() + story.len() {
        free -= story.len() + 1;
        footer.splice(0..0, std::iter::once(Line::default()).chain(story));
    }
    let notes = shell
        .notes()
        .iter()
        .flat_map(|note| wrapped_rows(note, width, theme.muted))
        .collect::<Vec<_>>();
    // What does not fit is cut off; the first note tells where to read all of it.
    if !notes.is_empty() && free > steps.len() + 1 {
        let notes = notes.into_iter().take(free - steps.len() - 1);
        let notes = std::iter::once(Line::default())
            .chain(notes)
            .collect::<Vec<_>>();
        free -= notes.len();
        footer.splice(0..0, notes);
    }
    footer.extend(main_keys);

    let shown = free.min(steps.len());
    let start = scroll_start(steps.len(), &focus, shown);
    let row = |rows: usize| u16::try_from(rows).unwrap_or(u16::MAX);
    let (rows, lines): (Vec<_>, Vec<_>) = steps.into_iter().skip(start).take(shown).unzip();
    paint_rows(frame, 0, &header);
    paint_rows(frame, row(header.len()), &lines);
    paint_rows(frame, row(height - footer.len()), &footer);
    StepArea {
        area: Rect::new(0, row(header.len()), width, row(shown)),
        rows,
    }
}

/// The rows of all steps with the step they belong to, and which of them are focused.
fn step_rows(
    shell: &OnboardingShell,
    values: &StepValues,
    width: u16,
    theme: &PresentedTheme,
) -> (Vec<(usize, Line)>, std::ops::Range<usize>) {
    let mut rows = Vec::new();
    let mut focus = 0..0;
    for (index, section) in shell.sections().iter().enumerate() {
        let focused = section.section_id == shell.focused_section();
        let mut text = format!(
            "{} {}",
            if focused { ">" } else { " " },
            setup_section_title(section.section_id)
        );
        if let Some(value) = values.get(&section.section_id) {
            text.push_str(": ");
            text.push_str(value);
        }
        if section.status == SetupSectionStatus::Skipped {
            text.push_str(" (skipped)");
        }
        let style = if focused { theme.focused } else { theme.text };
        let start = rows.len();
        rows.extend(
            wrapped_rows(&text, width, style)
                .into_iter()
                .map(|line| (index, line)),
        );
        if focused {
            focus = start..rows.len();
        }
    }
    (rows, focus)
}

/// The text of the whole screen, with the cells of a row joined.
#[cfg(test)]
pub fn rendered(shell: &OnboardingShell, width: u16, height: u16) -> String {
    tests::render(shell, width, height).0.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_tui::buffer::Buffer;
    use bmux_tui::frame::Frame;

    pub fn render(shell: &OnboardingShell, width: u16, height: u16) -> (Vec<String>, StepArea) {
        let theme = crate::theme::resolve_configured_theme(
            &bcode_config::TuiConfig::default(),
            std::path::Path::new("."),
        );
        let keymap = BmuxKeyMap::from_config(&bcode_config::TuiConfig::default());
        let values = BTreeMap::from([
            (SetupSectionId::Providers, "仕事用アカウント 👩‍💻".to_owned()),
            (SetupSectionId::Models, "example-model".to_owned()),
        ]);
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
        let steps = render_onboarding(
            shell,
            &values,
            &mut PaintCx::new(&mut Frame::new(&mut buffer)),
            &SettingsDbHealth::Available,
            &theme,
            &keymap,
        );
        let rows = (0..height)
            .map(|y| buffer.row_symbols(y).unwrap_or_default())
            .collect();
        (rows, steps)
    }

    fn shell() -> OnboardingShell {
        OnboardingShell::from_reconciliation(
            &[],
            &bcode_settings::SetupConfigSummary::default().reconciliation_input(),
        )
    }

    #[test]
    fn the_focused_step_and_the_way_out_stay_visible() {
        for (width, height) in [(80, 24), (40, 12), (30, 8)] {
            let mut shell = shell();
            shell.set_status_message(
                "Not ready: The provider refused the account. Choose Start to try again."
                    .to_owned(),
            );
            for section in self::shell().sections().iter().map(|step| step.section_id) {
                shell.focus_section(section);
                let (rows, _) = render(&shell, width, height);
                let screen = rows.join("\n");
                let title = format!("> {}", setup_section_title(section));
                assert!(screen.contains(&title), "{width}x{height}: {screen}");
                assert!(screen.contains("close"), "{width}x{height}: {screen}");
            }
        }
    }

    #[test]
    fn the_pointer_reaches_exactly_the_painted_steps() {
        let shell = shell();
        for (width, height) in [(80, 24), (40, 12), (12, 20), (3, 3), (1, 1), (0, 0)] {
            let (rows, steps) = render(&shell, width, height);
            for y in 0..height.saturating_add(3) {
                let step = steps.step_at(Point::new(0, y));
                if let Some(step) = step {
                    assert!(step < shell.sections().len());
                    // A very narrow window wraps the indentation onto a row of its own.
                    assert!(
                        width < 40 || !rows[usize::from(y)].trim().is_empty(),
                        "{rows:?}"
                    );
                }
                assert_eq!(steps.step_at(Point::new(width, y)), None);
            }
            for (index, section) in shell.sections().iter().enumerate() {
                let title = setup_section_title(section.section_id);
                let painted = rows
                    .iter()
                    .position(|row| row.get(2..).is_some_and(|row| row.starts_with(title)));
                if width >= 40
                    && let Some(y) = painted
                {
                    let y = u16::try_from(y).unwrap();
                    assert_eq!(steps.step_at(Point::new(0, y)), Some(index));
                }
            }
        }
    }

    #[test]
    fn the_source_of_the_model_shows_where_there_is_room() {
        let mut shell = shell();
        shell.show_selection(&bcode_config::BcodeConfig::default());
        let note = shell.notes()[0].clone();
        assert!(rendered(&shell, 80, 24).contains(&note));
        // The steps and the keys come first.
        let small = rendered(&shell, 40, 8);
        assert!(!small.contains(&note), "{small}");
        assert!(
            small.contains("> Account") && small.contains("close"),
            "{small}"
        );
    }
}
