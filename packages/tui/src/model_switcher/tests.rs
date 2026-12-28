//! Model switcher behavior: grouping, search, choosing, and drawing.

mod performance;

use super::inventory::{
    Access, CurrentChoice, Entry, Fix, Readiness, Row, SectionKind, Source, SourceKey, SourceState,
    SourceUpdate,
};
use super::view::SwitcherTheme;
use super::{ModelSwitcher, Outcome};
use bcode_config::model_choices::ModelChoices;
use bcode_model::execution::{
    ExecutionBillingRoute, ExecutionModel, ExecutionModelAccess, ExecutionModelProvenance,
    ExecutionModelReadiness, ExecutionRoute,
};
use bmux_keyboard::{KeyCode, KeyStroke, Modifiers};
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::paint::PaintCx;

fn model(id: &str, name: &str, route: ExecutionRoute, reasoning: bool) -> ExecutionModel {
    ExecutionModel {
        model: bcode_model::ModelInfo {
            model_id: id.into(),
            display_name: name.into(),
            is_default: false,
            context_window: Some(200_000),
            max_output_tokens: Some(64_000),
            max_image_input_base64_bytes: None,
            capabilities: [bcode_model::ModelCapability::ToolCalls].into(),
            feature_support: bcode_model::ModelFeatureSupport::default(),
            reasoning: reasoning.then(|| bcode_model::ModelReasoningInfo {
                effort_values: vec!["low".into(), "medium".into(), "high".into()],
                default_effort: Some("medium".into()),
                ..bcode_model::ModelReasoningInfo::default()
            }),
            cache: bcode_model::ModelCacheInfo::default(),
            metadata_source: None,
            pricing: None,
            api_surface: None,
            visibility: bcode_model::ModelVisibility::Visible,
        },
        native_model_id: id.into(),
        route,
        account_reference: None,
        billing_route: ExecutionBillingRoute::NativeSubscription,
        confirmed_model_id: None,
        provenance: ExecutionModelProvenance::HarnessDiscovery,
        readiness: ExecutionModelReadiness::RouteReady {
            model_access: ExecutionModelAccess::Unknown,
        },
    }
}

fn native_route() -> ExecutionRoute {
    ExecutionRoute::ManagedHarness {
        instance_id: "claude".into(),
        plugin_id: "bcode.claude-code".into(),
    }
}

fn provider_route() -> ExecutionRoute {
    ExecutionRoute::ModelProvider {
        provider_plugin_id: "openai".into(),
    }
}

fn source(key: SourceKey, title: &str) -> Source {
    Source {
        key,
        title: title.into(),
        detail: String::new(),
        state: SourceState::Ready,
    }
}

fn native_key() -> SourceKey {
    SourceKey::Native {
        instance_id: "claude".into(),
    }
}

fn provider_key() -> SourceKey {
    SourceKey::Provider {
        plugin_id: "openai".into(),
    }
}

fn native_update() -> SourceUpdate {
    let key = native_key();
    SourceUpdate {
        source: source(key.clone(), "Claude Code"),
        entries: vec![
            Entry::new(
                key.clone(),
                model("opus", "Opus 5.5", native_route(), true),
                Access::Direct,
                Readiness::Available,
            ),
            Entry::new(
                key,
                model("haiku", "Haiku 5.5", native_route(), false),
                Access::Direct,
                Readiness::Available,
            ),
        ],
    }
}

fn provider_update() -> SourceUpdate {
    let key = provider_key();
    SourceUpdate {
        source: source(key.clone(), "OpenAI"),
        entries: vec![
            Entry::new(
                key.clone(),
                model("gpt-5.5", "GPT-5.5", provider_route(), true),
                Access::Direct,
                Readiness::Confirmed,
            ),
            Entry::new(
                key,
                model("gpt-old", "GPT Old", provider_route(), false),
                Access::Direct,
                Readiness::Unavailable("Not available on this account".into()),
            ),
        ],
    }
}

fn connect_update() -> SourceUpdate {
    let candidate = bcode_provider_auth_models::external::ExternalAuthCandidate {
        binding_id: "binding".into(),
        target: bcode_provider_auth_models::external::ExternalAuthTarget {
            plugin_id: "openai".into(),
            provider_id: "openai".into(),
            method_id: "api-key".into(),
            source_id: "pi".into(),
        },
        application: "Pi".into(),
        available: true,
    };
    SourceUpdate {
        source: source(SourceKey::Connect, "Available to connect"),
        entries: vec![Entry::new(
            SourceKey::Connect,
            model("Pi", "Pi", provider_route(), false),
            Access::Connect(Box::new(candidate)),
            Readiness::Action {
                fix: Fix::Connect,
                reason: "Pi is signed in.".into(),
            },
        )],
    }
}

fn keymap() -> crate::keymap::BmuxKeyMap {
    crate::keymap::BmuxKeyMap::from_config(&bcode_config::BcodeConfig::default().tui)
}

fn switcher(current: Option<&str>, choices: ModelChoices) -> ModelSwitcher {
    let mut switcher = ModelSwitcher::new(
        CurrentChoice {
            route: current.map(|_| native_route()),
            model_id: current.map(ToOwned::to_owned),
            account_reference: None,
        },
        choices,
        keymap(),
    );
    // The listing order is fixed, whatever the order of the reports.
    switcher.apply(connect_update());
    switcher.apply(native_update());
    switcher.apply(provider_update());
    switcher.discovered();
    switcher
}

const fn key(code: KeyCode) -> KeyStroke {
    KeyStroke::simple(code)
}

const fn ctrl(character: char) -> KeyStroke {
    KeyStroke {
        key: KeyCode::Char(character),
        modifiers: Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        },
    }
}

fn type_text(switcher: &mut ModelSwitcher, text: &str) {
    for character in text.chars() {
        switcher.key(key(KeyCode::Char(character)));
    }
}

fn headings(switcher: &ModelSwitcher) -> Vec<String> {
    switcher
        .rows
        .iter()
        .filter_map(|row| match row {
            Row::Heading { title, .. } => Some(title.clone()),
            Row::Choice { .. } => None,
        })
        .collect()
}

fn opus_key() -> String {
    super::inventory::choice_key(&native_route(), "opus", &Access::Direct)
}

#[test]
fn sections_list_current_favorites_and_recent_before_sources_in_fixed_order() {
    let mut choices = ModelChoices::default();
    choices.toggle_favorite(&super::inventory::choice_key(
        &provider_route(),
        "gpt-5.5",
        &Access::Direct,
    ));
    choices.record_recent(&super::inventory::choice_key(
        &native_route(),
        "haiku",
        &Access::Direct,
    ));
    let switcher = switcher(Some("opus"), choices);
    assert_eq!(
        headings(&switcher),
        [
            "Current",
            "Favorites",
            "Recent",
            "Claude Code",
            "OpenAI",
            "Available to connect"
        ]
    );
    assert_eq!(switcher.active_entry().unwrap().key, opus_key());
}

#[test]
fn search_ranks_matches_and_drops_personal_sections() {
    let mut choices = ModelChoices::default();
    choices.record_recent(&opus_key());
    let mut switcher = switcher(Some("opus"), choices);
    type_text(&mut switcher, "gpt");
    assert_eq!(headings(&switcher), ["OpenAI"]);
    assert!(switcher.rows.iter().all(|row| !matches!(
        row,
        Row::Heading {
            kind: SectionKind::Recent,
            ..
        }
    )));
    assert_eq!(switcher.active_entry().unwrap().title(), "GPT-5.5");
    // A source title matches too.
    switcher.key(key(KeyCode::Escape));
    type_text(&mut switcher, "claude");
    assert_eq!(headings(&switcher), ["Claude Code"]);
    // Escape clears the search first, then closes.
    assert_eq!(switcher.key(key(KeyCode::Escape)), Outcome::Redraw);
    assert_eq!(switcher.key(key(KeyCode::Escape)), Outcome::Close);
}

#[test]
fn local_inventory_is_searchable_but_only_discovery_can_make_it_selectable() {
    let report = provider_update();
    let mut cache = bcode_model_catalog::inventory::InventoryCache::default();
    cache.record(
        "openai",
        report.entries.iter().map(|entry| &entry.model.model),
    );
    let mut switcher =
        ModelSwitcher::new(CurrentChoice::default(), ModelChoices::default(), keymap());
    switcher.inventory = super::inventory::Inventory::local(&cache, Vec::new());
    switcher.refresh();
    assert!(
        switcher
            .inventory()
            .entries()
            .iter()
            .any(|entry| entry.model.model.model_id == "gpt-6.3-astra")
    );
    assert!(
        switcher
            .inventory()
            .entries()
            .iter()
            .all(|entry| !entry.readiness.selectable())
    );
    switcher.paste("gpt-5.5");
    let key = &report.entries[0].key;
    assert!(switcher.inventory().chosen_listing(key).is_none());
    for state in [SourceState::Loading, SourceState::Failed("offline".into())] {
        switcher.apply(SourceUpdate {
            source: Source {
                state,
                ..report.source.clone()
            },
            entries: Vec::new(),
        });
        assert!(
            !switcher
                .inventory()
                .entry(key)
                .unwrap()
                .readiness
                .selectable()
        );
        assert!(!matches!(switcher.activate(), Outcome::Choose(_)));
    }
    switcher.apply(report.clone());
    assert!(
        switcher
            .inventory()
            .entry(key)
            .unwrap()
            .readiness
            .selectable()
    );
    assert_eq!(
        switcher
            .inventory()
            .entries()
            .iter()
            .filter(|entry| entry.key == *key)
            .count(),
        1
    );
    switcher.apply(SourceUpdate {
        source: report.source.clone(),
        entries: Vec::new(),
    });
    assert!(
        switcher
            .inventory()
            .entry(key)
            .is_none_or(|entry| !entry.readiness.selectable())
    );
}

/// What the agent of [`native_update`] listed last, as the host stored it.
fn listed(names: &[&str]) -> Vec<bcode_model_catalog::agent_models::AgentModelList> {
    use bcode_model_catalog::agent_models::{AgentIdentity, AgentModel, load, record};
    let directory = tempfile::tempdir().unwrap();
    let program = std::env::current_exe().unwrap();
    let instance: bcode_harness_models::HarnessInstance =
        serde_json::from_value(serde_json::json!({
            "instance_id": "claude",
            "plugin_id": "bcode.claude-code",
            "executable": program,
            "config_namespace": "native-default",
            "auth": {
                "provider_id": "bcode.claude-code",
                "profile": "native",
                "credential_namespace": "native-default",
                "custody": "native_managed",
            },
        }))
        .unwrap();
    let models = names.iter().map(|name| AgentModel {
        model_id: (*name).to_owned(),
        display_name: (*name).to_owned(),
    });
    record(
        directory.path(),
        &AgentIdentity::of(&instance),
        "1.0.0",
        models,
    )
    .unwrap();
    load(directory.path())
}

fn seeded(names: &[&str]) -> ModelSwitcher {
    let mut switcher =
        ModelSwitcher::new(CurrentChoice::default(), ModelChoices::default(), keymap());
    switcher.seed(&known(names));
    switcher
}

fn known(names: &[&str]) -> super::KnownModels {
    super::KnownModels {
        agents: listed(names),
        ..super::KnownModels::default()
    }
}

/// The picker of a conversation with the provider's `gpt-5.5`, over what is `known`.
fn in_conversation(names: &[&str]) -> ModelSwitcher {
    let mut switcher = ModelSwitcher::new(
        CurrentChoice {
            route: Some(provider_route()),
            model_id: Some("gpt-5.5".into()),
            account_reference: None,
        },
        ModelChoices::default(),
        keymap(),
    );
    switcher.set_in_conversation(true);
    switcher.seed(&known(names));
    switcher
}

#[test]
fn a_conversation_never_selects_another_agent_by_itself() {
    let mut switcher = in_conversation(&["opus", "haiku"]);
    let own = |switcher: &ModelSwitcher| {
        switcher
            .active_entry()
            .is_none_or(|entry| entry.model.route == provider_route())
    };
    // The first frame already offers the other agent, but Enter does not go there.
    assert!(own(&switcher));
    assert!(!matches!(
        switcher.key(key(KeyCode::Enter)),
        Outcome::Choose(_)
    ));
    switcher.apply(native_update());
    assert!(own(&switcher));
    switcher.apply(provider_update());
    assert_eq!(active_model(&switcher), "gpt-5.5");
    switcher.discovered();
    assert_eq!(active_model(&switcher), "gpt-5.5");
}

#[test]
fn a_conversation_whose_model_is_nowhere_listed_waits_for_the_user() {
    let mut switcher = ModelSwitcher::new(
        CurrentChoice {
            route: Some(native_route()),
            model_id: Some("retired".into()),
            account_reference: None,
        },
        ModelChoices::default(),
        keymap(),
    );
    switcher.set_in_conversation(true);
    switcher.apply(native_update());
    switcher.apply(provider_update());
    switcher.discovered();
    assert_eq!(switcher.active_entry(), None);
    paint(&mut switcher, 140, 40);
    paint(&mut switcher, 40, 12);
    assert_eq!(switcher.key(key(KeyCode::Enter)), Outcome::Redraw);
    switcher.key(key(KeyCode::Down));
    assert_eq!(active_model(&switcher), "opus");
}

#[test]
fn an_answer_never_moves_the_selection_that_was_shown() {
    // Not moved by the user, and still what an Enter on its way means.
    let mut switcher = seeded(&["haiku"]);
    assert_eq!(active_model(&switcher), "haiku");
    switcher.apply(provider_update());
    switcher.apply(native_update());
    switcher.discovered();
    assert_eq!(active_model(&switcher), "haiku");
}

#[test]
fn what_nobody_vouches_for_is_no_default_while_a_better_row_may_come() {
    let mut switcher = seeded(&[]);
    // A provider whose access is not checked answers before the agents.
    let mut update = provider_update();
    for entry in &mut update.entries {
        entry.readiness = Readiness::Available;
    }
    switcher.apply(update.clone());
    assert_eq!(switcher.active_entry(), None);
    switcher.apply(native_update());
    assert_eq!(active_model(&switcher), "opus");
    // Without any agent it is the default in the end.
    let mut switcher = seeded(&[]);
    switcher.apply(update);
    switcher.discovered();
    assert_eq!(active_model(&switcher), "gpt-5.5");
}

#[test]
fn a_search_before_the_answers_does_not_stay_on_a_row_that_cannot_be_used() {
    let mut switcher = seeded(&[]);
    let mut update = provider_update();
    for entry in &mut update.entries {
        entry.readiness = Readiness::Unavailable("not checked yet".into());
        entry.model.model.display_name = "Opus of a provider".into();
    }
    switcher.apply(update);
    type_text(&mut switcher, "opus");
    assert_eq!(switcher.active_entry(), None);
    switcher.apply(native_update());
    assert_eq!(active_model(&switcher), "opus");
}

#[test]
fn a_selected_model_that_the_agent_dropped_stays_as_unavailable() {
    let mut switcher = seeded(&["retired", "opus"]);
    assert_eq!(active_model(&switcher), "retired");
    switcher.apply(native_update());
    assert_eq!(active_model(&switcher), "retired");
    let Readiness::Unavailable(reason) = &switcher.active_entry().unwrap().readiness else {
        panic!("it cannot be used any more");
    };
    assert!(reason.contains("Claude Code"), "{reason}");
    assert_eq!(switcher.key(key(KeyCode::Enter)), Outcome::Redraw);
    // It goes when the user is elsewhere at the next answer.
    switcher.key(key(KeyCode::Home));
    switcher.apply(native_update());
    assert!(
        switcher
            .inventory()
            .entries()
            .iter()
            .all(|entry| entry.model.model.model_id != "retired")
            || active_model(&switcher) == "retired"
    );
}

fn active_model(switcher: &ModelSwitcher) -> &str {
    &switcher.active_entry().unwrap().model.model.model_id
}

#[test]
fn the_first_frame_offers_what_an_agent_listed_last() {
    let mut switcher = seeded(&["opus", "haiku"]);
    let Outcome::Choose(choice) = switcher.key(key(KeyCode::Enter)) else {
        panic!("a listed model can be used before the agent answers");
    };
    assert_eq!(choice.entry.model.route, native_route());
    assert_eq!(choice.entry.model.model.model_id, "opus");
    // It is told as what it is, not as access that was checked.
    assert_eq!(choice.entry.readiness, Readiness::Listed);
    assert!(switcher.loading());
}

#[test]
fn a_refresh_moves_neither_the_default_nor_a_placed_selection() {
    let mut switcher = seeded(&["haiku", "opus"]);
    assert_eq!(active_model(&switcher), "haiku");
    // The agent now lists another model first.
    switcher.apply(native_update());
    assert_eq!(active_model(&switcher), "haiku");
    assert_eq!(
        switcher.active_entry().unwrap().readiness,
        Readiness::Available
    );

    let mut switcher = seeded(&["opus", "haiku"]);
    switcher.key(key(KeyCode::Down));
    switcher.apply(native_update());
    switcher.apply(provider_update());
    assert_eq!(active_model(&switcher), "haiku");
}

#[test]
fn listed_models_stay_when_the_agent_does_not_answer_and_go_with_the_agent() {
    let report = |state, entries| SourceUpdate {
        source: Source {
            state,
            ..source(native_key(), "Claude Code")
        },
        entries,
    };
    // Models that ship with Bcode are listed besides those of the agent.
    let usable = |switcher: &ModelSwitcher| {
        switcher
            .inventory()
            .entries()
            .iter()
            .filter(|entry| entry.model.route == native_route() && entry.readiness.selectable())
            .count()
    };
    let mut switcher = seeded(&["opus"]);
    switcher.apply(report(SourceState::Failed("offline".into()), Vec::new()));
    assert_eq!(active_model(&switcher), "opus");
    assert!(!switcher.loading());

    // Another account is set up by now: the source says that it has listed nothing yet.
    let mut switcher = seeded(&["opus"]);
    switcher.apply(report(SourceState::Loading, Vec::new()));
    assert_eq!(usable(&switcher), 0);

    let mut switcher = seeded(&["opus"]);
    switcher.apply(report(SourceState::Gone, Vec::new()));
    assert_eq!(usable(&switcher), 0);
    // Only the selected row is left, to tell why it cannot be used.
    assert_eq!(active_model(&switcher), "opus");
    switcher.active = None;
    switcher.apply(report(SourceState::Gone, Vec::new()));
    assert!(
        switcher
            .inventory()
            .sources()
            .all(|source| source.key != native_key())
    );
}

#[test]
fn only_a_ready_direct_choice_can_refresh_its_listing() {
    let mut inventory = super::inventory::Inventory::default();
    let mut report = provider_update();
    let key = report.entries[0].key.clone();
    report.entries[1].model.account_reference = Some("other".into());
    inventory.apply(report.clone());
    let groups = inventory.chosen_listing(&key).unwrap().with_bundled();
    assert_eq!(groups["openai"].len(), 1);
    assert_eq!(groups["openai"][0].model_id, "gpt-5.5");
    inventory.loading(Source {
        state: SourceState::Loading,
        ..report.source.clone()
    });
    assert!(inventory.entry(&key).is_none());
    assert!(inventory.chosen_listing(&key).is_none());
    report.entries[0].model.account_reference = Some("private".into());
    inventory.apply(report);
    assert!(inventory.chosen_listing(&key).is_none());
}

#[test]
fn selection_survives_sources_reporting_later() {
    let mut switcher =
        ModelSwitcher::new(CurrentChoice::default(), ModelChoices::default(), keymap());
    switcher.apply(native_update());
    switcher.key(key(KeyCode::Down));
    assert_eq!(switcher.active_entry().unwrap().title(), "Haiku 5.5");
    switcher.apply(provider_update());
    switcher.apply(native_update());
    assert_eq!(switcher.active_entry().unwrap().title(), "Haiku 5.5");
}

#[test]
fn explicit_route_survives_filter_edits_and_clearing_search() {
    let mut switcher = switcher(None, ModelChoices::default());
    switcher.key(key(KeyCode::Down));
    switcher.paste("claud");
    assert_eq!(switcher.active_entry().unwrap().title(), "Haiku 5.5");
    type_text(&mut switcher, "e");
    assert_eq!(switcher.active_entry().unwrap().title(), "Haiku 5.5");
    switcher.key(key(KeyCode::Escape));
    assert_eq!(switcher.active_entry().unwrap().title(), "Haiku 5.5");
    type_text(&mut switcher, "gpt");
    assert_eq!(switcher.active_entry().unwrap().title(), "GPT-5.5");
}

#[test]
fn replaced_source_cannot_transfer_selection_through_a_reused_index() {
    let mut switcher =
        ModelSwitcher::new(CurrentChoice::default(), ModelChoices::default(), keymap());
    switcher.apply(native_update());
    switcher.apply(provider_update());
    switcher.key(key(KeyCode::Down));
    let mut update = native_update();
    update.entries.truncate(1);
    switcher.apply(update);
    assert_eq!(switcher.active_entry().unwrap().title(), "Haiku 5.5");
    assert!(!switcher.active_entry().unwrap().readiness.selectable());
}

#[test]
fn choosing_uses_ready_models_with_effort_and_starts_fixes_for_others() {
    let mut switcher = switcher(None, ModelChoices::default());
    assert_eq!(switcher.active_entry().unwrap().title(), "Opus 5.5");
    // Native tools choose their own effort.
    assert_eq!(switcher.key(key(KeyCode::Right)), Outcome::Ignored);
    let Outcome::Choose(choice) = switcher.key(key(KeyCode::Enter)) else {
        panic!("ready rows are chosen");
    };
    assert_eq!(choice.entry.key, opus_key());
    assert_eq!(choice.effort, None);

    switcher.key(key(KeyCode::Down));
    switcher.key(key(KeyCode::Down));
    assert_eq!(switcher.active_entry().unwrap().title(), "GPT-5.5");
    switcher.key(key(KeyCode::Right));
    let Outcome::Choose(choice) = switcher.key(key(KeyCode::Enter)) else {
        panic!("ready rows are chosen");
    };
    assert_eq!(choice.effort.as_deref(), Some("high"));

    switcher.key(key(KeyCode::End));
    assert!(matches!(
        switcher.key(key(KeyCode::Enter)),
        Outcome::Connect(candidate) if candidate.application == "Pi"
    ));

    switcher.key(key(KeyCode::Up));
    assert_eq!(switcher.active_entry().unwrap().title(), "GPT Old");
    assert_eq!(switcher.key(key(KeyCode::Enter)), Outcome::Redraw);
    assert!(switcher.notice.as_ref().is_some_and(|notice| notice.error));
}

#[test]
fn favorites_toggle_and_ask_to_be_saved() {
    let mut switcher = switcher(None, ModelChoices::default());
    let Outcome::SaveChoices(saved) = switcher.key(ctrl('f')) else {
        panic!("favorites are saved");
    };
    assert!(saved.favorites.contains(&opus_key()));
    assert_eq!(headings(&switcher)[0], "Favorites");
    // The selection stays on the same row rather than jumping to the new section.
    assert_eq!(switcher.active_entry().unwrap().key, opus_key());
}

fn paint(switcher: &mut ModelSwitcher, width: u16, height: u16) -> (Vec<String>, SwitcherTheme) {
    let theme = SwitcherTheme::from_presented(&crate::render::semantic_state_theme());
    let area = Rect::new(0, 0, width, height);
    let mut buffer = Buffer::empty(area);
    {
        let mut frame = Frame::new(&mut buffer);
        switcher.paint(&theme, area, &mut PaintCx::new(&mut frame));
    }
    let rows = (0..height)
        .filter_map(|row| buffer.row_symbols(row))
        .collect();
    (rows, theme)
}

fn row_of(rows: &[String], text: &str) -> u16 {
    u16::try_from(
        rows.iter()
            .position(|row| row.contains(text))
            .unwrap_or_else(|| panic!("{text} painted: {rows:#?}")),
    )
    .unwrap()
}

fn click(x: u16, y: u16) -> Event {
    Event::Mouse(MouseEvent::new(
        MouseEventKind::Down(MouseButton::Left),
        Point::new(x, y),
    ))
}

#[test]
fn wide_layout_shows_details_and_mouse_selects_then_uses() {
    let mut switcher = switcher(Some("opus"), ModelChoices::default());
    let (rows, theme) = paint(&mut switcher, 140, 40);
    let text = rows.join("\n");
    assert!(text.contains("Switch model"), "{text}");
    assert!(text.contains("CLAUDE CODE"), "{text}");
    assert!(text.contains("Runs in"), "{text}");

    let haiku = row_of(&rows, "Haiku 5.5");
    let column = u16::try_from(rows[usize::from(haiku)].find("Haiku").unwrap()).unwrap();
    assert_eq!(
        switcher.mouse(&click(column, haiku), &theme),
        Outcome::Redraw
    );
    assert_eq!(switcher.active_entry().unwrap().title(), "Haiku 5.5");
    paint(&mut switcher, 140, 40);
    assert!(matches!(
        switcher.mouse(&click(column, haiku), &theme),
        Outcome::Choose(choice) if choice.entry.model.model.model_id == "haiku"
    ));
}

#[test]
fn browse_distinguishes_route_access_and_explains_empty_search() {
    let mut switcher = switcher(Some("opus"), ModelChoices::default());
    let (rows, _) = paint(&mut switcher, 140, 40);
    let current = rows
        .iter()
        .find(|row| row.contains("Opus 5.5") && row.contains("Claude Code"))
        .expect("model row with route");
    assert!(
        current.contains("Claude Code") && !current.contains("On use"),
        "{current}"
    );
    let text = rows.join("\n");
    assert!(
        text.contains("Confirmed") && text.contains("Unavailable"),
        "{text}"
    );
    switcher.paste("zzzzzzzzzzzzzz");
    for width in [70, 140] {
        let text = paint(&mut switcher, width, 32).0.join("\n");
        assert!(
            text.contains("0 matches") && text.contains("Clear search"),
            "{text}"
        );
    }
    assert_eq!(switcher.key(key(KeyCode::Enter)), Outcome::Ignored);
}

#[test]
fn long_unicode_source_keeps_access_visible_across_resize() {
    let mut switcher = switcher(None, ModelChoices::default());
    let mut update = provider_update();
    update.source.title = "研究🧭e\u{301}".repeat(40);
    switcher.apply(update);
    switcher.paste("gpt");
    for width in [140, 70, 140] {
        let rows = paint(&mut switcher, width, 30).0;
        assert!(
            rows.iter()
                .any(|row| row.contains("GPT-5.5") && row.contains("Confirmed")),
            "{rows:?}"
        );
        assert_eq!(switcher.active_entry().unwrap().title(), "GPT-5.5");
    }
}

#[test]
fn same_model_on_another_provider_does_not_inherit_current_effort() {
    let mut switcher = switcher(Some("gpt-5.5"), ModelChoices::default());
    switcher.set_current_effort(Some("high".into()));
    type_text(&mut switcher, "gpt");
    let Outcome::Choose(choice) = switcher.key(key(KeyCode::Enter)) else {
        panic!("provider model should be selectable");
    };
    assert_eq!(choice.effort.as_deref(), Some("medium"));
}

#[test]
fn clicking_an_effort_chip_sets_the_effort() {
    let mut switcher = switcher(None, ModelChoices::default());
    switcher.key(key(KeyCode::Down));
    switcher.key(key(KeyCode::Down));
    let (rows, theme) = paint(&mut switcher, 140, 40);
    assert!(rows.join("\n").contains("Effort"));
    let line = row_of(&rows, " low ");
    let column = rows[usize::from(line)].find(" high ").unwrap();
    let column = u16::try_from(rows[usize::from(line)][..column].chars().count() + 2).unwrap();
    assert_eq!(
        switcher.mouse(&click(column, line), &theme),
        Outcome::Redraw
    );
    let Outcome::Choose(choice) = switcher.key(key(KeyCode::Enter)) else {
        panic!("chosen");
    };
    assert_eq!(choice.effort.as_deref(), Some("high"));
}

#[test]
fn clicking_outside_closes_and_narrow_layouts_stack_a_summary() {
    let mut switcher = switcher(None, ModelChoices::default());
    let (_, theme) = paint(&mut switcher, 140, 40);
    assert_eq!(switcher.mouse(&click(0, 0), &theme), Outcome::Close);

    let (rows, _) = paint(&mut switcher, 70, 24);
    let text = rows.join("\n");
    assert!(!text.contains("Runs in"), "{text}");
    assert!(text.contains("Opus 5.5"), "{text}");
}

#[test]
fn tiny_and_degenerate_areas_paint_without_panicking() {
    let mut switcher = switcher(Some("opus"), ModelChoices::default());
    for (width, height) in [(0, 0), (1, 1), (10, 3), (24, 8), (40, 12), (300, 100)] {
        paint(&mut switcher, width, height);
    }
    switcher.key(key(KeyCode::Tab));
    for (width, height) in [(1, 1), (24, 8), (140, 40)] {
        paint(&mut switcher, width, height);
    }
}

#[test]
fn compare_lists_each_model_once_and_sorts_by_clicked_heading() {
    let mut choices = ModelChoices::default();
    choices.toggle_favorite(&opus_key());
    let mut switcher = switcher(Some("opus"), choices);
    switcher.key(key(KeyCode::Tab));
    let (rows, theme) = paint(&mut switcher, 140, 40);
    let text = rows.join("\n");
    assert_eq!(text.matches("Opus 5.5").count(), 1, "{text}");
    assert!(
        !text.contains("Pi"),
        "connect offers are not models: {text}"
    );
    let header = row_of(&rows, "Model");
    let column = u16::try_from(rows[usize::from(header)].find("Model").unwrap()).unwrap();
    assert_eq!(
        switcher.mouse(&click(column, header), &theme),
        Outcome::Redraw
    );
    let (rows, _) = paint(&mut switcher, 140, 40);
    let first = row_of(&rows, "GPT-5.5");
    assert!(first < row_of(&rows, "Opus 5.5"), "{rows:#?}");
    switcher.key(key(KeyCode::Home));
    assert_eq!(switcher.active_entry().unwrap().title(), "GPT Old");
    switcher.key(key(KeyCode::Down));
    assert_eq!(switcher.active_entry().unwrap().title(), "GPT-5.5");
    switcher.key(key(KeyCode::Tab));
    assert_eq!(switcher.active_entry().unwrap().title(), "GPT-5.5");
}

#[test]
fn compare_never_activates_a_hidden_connect_offer() {
    let mut switcher =
        ModelSwitcher::new(CurrentChoice::default(), ModelChoices::default(), keymap());
    switcher.apply(connect_update());
    switcher.discovered();
    assert!(matches!(
        switcher.active_entry().unwrap().access,
        Access::Connect(_)
    ));
    switcher.key(key(KeyCode::Tab));
    type_text(&mut switcher, "pi");
    assert_eq!(switcher.key(key(KeyCode::Enter)), Outcome::Ignored);
}

#[test]
fn a_named_account_is_offered_first_until_a_model_was_chosen() {
    let listing = |account: &str| {
        super::discovery::account_update(bcode_model::ProviderAccountModels {
            account_reference: account.into(),
            provider_plugin_id: "bcode.openai-compatible".into(),
            display_name: format!("Provider {account}"),
            models: bcode_model::ModelList {
                models: vec![model("same-model", "Same model", provider_route(), false).model],
                catalog: bcode_model::ModelCatalogHints::default(),
            },
        })
    };
    let current = CurrentChoice {
        account_reference: Some("second".into()),
        ..CurrentChoice::default()
    };
    let mut switcher = ModelSwitcher::new(current, ModelChoices::default(), keymap());
    switcher.apply(listing("first"));
    switcher.apply(listing("second"));
    assert!(matches!(
        &switcher.active_entry().unwrap().access,
        Access::Account { account_reference } if account_reference == "second"
    ));
}

#[test]
fn accounts_sharing_an_adapter_keep_distinct_sources_and_recent_keys() {
    let listing = |account: &str| {
        super::discovery::account_update(bcode_model::ProviderAccountModels {
            account_reference: account.into(),
            provider_plugin_id: "bcode.openai-compatible".into(),
            display_name: format!("Provider {account}"),
            models: bcode_model::ModelList {
                models: vec![model("same-model", "Same model", provider_route(), false).model],
                catalog: bcode_model::ModelCatalogHints::default(),
            },
        })
    };
    let first = listing("first");
    let second = listing("second");
    assert_ne!(first.source.key, second.source.key);
    assert_ne!(first.entries[0].key, second.entries[0].key);
    assert_eq!(
        first.entries[0].model.account_reference.as_deref(),
        Some("first")
    );
    assert!(
        matches!(&second.entries[0].access, Access::Account { account_reference } if account_reference == "second")
    );
    assert_eq!(
        first.entries[0].model.readiness,
        ExecutionModelReadiness::Unknown
    );
    let mut inventory = super::inventory::Inventory::default();
    let selected_key = second.entries[0].key.clone();
    inventory.apply(first);
    inventory.apply(second);
    let current = CurrentChoice {
        route: Some(ExecutionRoute::ModelProvider {
            provider_plugin_id: "bcode.openai-compatible".into(),
        }),
        model_id: Some("same-model".into()),
        account_reference: Some("second".into()),
    };
    let rows = inventory.rows("", &current, &std::collections::BTreeSet::new(), &[]);
    let marked: Vec<_> = rows
        .iter()
        .filter_map(|row| match row {
            Row::Choice {
                entry,
                current: true,
                ..
            } => Some(inventory.entries()[*entry].key.clone()),
            _ => None,
        })
        .collect();
    assert_ne!(marked, Vec::<String>::new());
    assert!(marked.iter().all(|key| key == &selected_key));
}
