use base64::Engine as _;
use bcode_plugin_sdk::tui::{PluginTuiSessionState, PluginTuiSessionStatus};

use super::{MAX_TEXT_CHARS, registry};

const MARKER: &str = "2f1c-launch-token";

/// What a BMUX pane with `marker` takes from a program's output, by the rules of its pane
/// runtime: marked reports of known states, and titles.
struct FakePane {
    marker: &'static str,
    title: Option<String>,
    reports: Vec<(String, String, String)>,
    /// What is left for the screen.
    screen: String,
}

impl FakePane {
    const fn new(marker: &'static str) -> Self {
        Self {
            marker,
            title: None,
            reports: Vec::new(),
            screen: String::new(),
        }
    }

    fn read(&mut self, output: &[u8]) {
        let mut rest = std::str::from_utf8(output).expect("UTF-8 output");
        while let Some(start) = rest.find("\x1b]") {
            self.screen.push_str(&rest[..start]);
            let sequence = &rest[start + 2..];
            let end = sequence.find('\x07').expect("a complete sequence");
            self.osc(&sequence[..end]);
            rest = &sequence[end + 1..];
        }
        self.screen.push_str(rest);
    }

    fn osc(&mut self, payload: &str) {
        if let Some(title) = payload.strip_prefix("2;") {
            self.title = (!title.trim().is_empty()).then(|| title.to_owned());
            return;
        }
        let Some(report) = payload
            .strip_prefix("633;bmux;")
            .and_then(|rest| rest.strip_prefix(self.marker))
            .and_then(|rest| rest.strip_prefix(";agent;"))
        else {
            return;
        };
        let fields = report.split(';').collect::<Vec<_>>();
        let [state, name, message] = fields[..] else {
            panic!("fields of a report: {fields:?}");
        };
        assert!(["working", "blocked", "idle", "release"].contains(&state));
        let text = |field: &str| {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(field)
                .expect("padded base64");
            let text = String::from_utf8(bytes).expect("UTF-8 field");
            assert!(!text.chars().any(char::is_control), "{text:?}");
            text
        };
        self.reports
            .push((state.to_owned(), text(name), text(message)));
    }
}

fn status(title: Option<&str>, state: PluginTuiSessionState) -> PluginTuiSessionStatus {
    PluginTuiSessionStatus {
        title: title.map(str::to_owned),
        state,
    }
}

fn report(status: Option<&PluginTuiSessionStatus>) -> Vec<u8> {
    registry(Some(MARKER.to_owned()))
        .status_reporter()
        .expect("a reporter in a pane")
        .report(status)
}

#[test]
fn a_pane_learns_the_title_and_each_state() {
    let mut pane = FakePane::new(MARKER);
    for state in [
        PluginTuiSessionState::Idle,
        PluginTuiSessionState::Working,
        PluginTuiSessionState::Waiting {
            reason: "Approval needed: shell".to_owned(),
        },
        PluginTuiSessionState::Failed {
            reason: "no quota".to_owned(),
        },
    ] {
        pane.read(&report(Some(&status(Some("Fix the parser"), state))));
        assert_eq!(pane.title.as_deref(), Some("Fix the parser"));
    }
    pane.read(&report(None));
    let reports = pane
        .reports
        .iter()
        .map(|(state, name, message)| (state.as_str(), name.as_str(), message.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        reports,
        [
            ("idle", "bcode", ""),
            ("working", "bcode", ""),
            ("blocked", "bcode", "Approval needed: shell"),
            ("idle", "bcode", "Failed: no quota"),
            ("release", "bcode", ""),
        ]
    );
    assert_eq!(
        pane.title, None,
        "a session that leaves takes its title back"
    );
    assert_eq!(pane.screen, "", "nothing is drawn");
}

#[test]
fn outside_a_pane_nothing_is_registered() {
    for marker in [None, Some(""), Some("a;b"), Some("a\x07b"), Some("a b")] {
        assert!(
            registry(marker.map(str::to_owned))
                .status_reporter()
                .is_none(),
            "{marker:?}"
        );
    }
}

#[test]
fn a_pane_ignores_the_marker_of_another_execution() {
    let mut pane = FakePane::new("a-newer-token");
    pane.read(&report(Some(&status(None, PluginTuiSessionState::Working))));
    assert_eq!(pane.reports, []);
    assert_eq!(pane.screen, "");
}

#[test]
fn untrusted_text_stays_inside_its_field() {
    let hostile = "a\x07\x1b]0;evil\x07\n\u{9c}b;c";
    let mut pane = FakePane::new(MARKER);
    pane.read(&report(Some(&status(
        Some(hostile),
        PluginTuiSessionState::Waiting {
            reason: hostile.to_owned(),
        },
    ))));
    let title = pane.title.as_deref().expect("title");
    assert!(title.starts_with("a  ]0;evil"), "{title:?}");
    assert_eq!(pane.reports[0].2, title);
    assert_eq!(pane.screen, "");

    let long = "長".repeat(5_000);
    pane.read(&report(Some(&status(
        Some(&long),
        PluginTuiSessionState::Failed {
            reason: long.clone(),
        },
    ))));
    assert_eq!(pane.title.unwrap().chars().count(), MAX_TEXT_CHARS);
    assert_eq!(pane.reports[1].2.chars().count(), MAX_TEXT_CHARS);
}
