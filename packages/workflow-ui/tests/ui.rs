//! Behavior of the workflow UI over a live engine: rendering at every size, a growing run,
//! hit regions, folding, keyboard navigation, inspector actions, editing, wide text and resize.

mod support;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bcode_workflow_ui::graph::Selection;
use bcode_workflow_ui::models::{Readiness, RunStatus, SignalKey, Step, StepKey, Workflow};
use bcode_workflow_ui::state::{Area, Pane};
use bcode_workflow_ui::ui_models::{
    AbortTarget, FeedState, SignalTarget, StartRun, TaskTarget, approval_value,
};
use bcode_workflow_ui::{WorkflowUi, render_buffer};
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use bmux_tui::geometry::{Point, Rect};
use bmux_tui::hit::HitMap;
use bmux_tui_components::plane::ItemId;
use serde_json::{Value, json};
use support::{Call, EngineHost, release, settle_ui, sleep, ui, wait};

const WIDE: (u16, u16) = (150, 40);
const MEDIUM: (u16, u16) = (96, 30);
const NARROW: (u16, u16) = (50, 24);

fn render(ui: &mut WorkflowUi, (width, height): (u16, u16)) -> (Buffer, HitMap) {
    let now = Instant::now();
    // Settle the camera, then draw the frame input will be tested against.
    let _ = render_buffer(ui, width, height, now);
    let _ = ui.advance(now + Duration::from_secs(5));
    render_buffer(ui, width, height, now + Duration::from_secs(5))
}

fn text(buffer: &Buffer) -> String {
    (0..buffer.area().height)
        .map(|y| {
            buffer
                .row_symbols(y)
                .unwrap_or_default()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn key(ui: &mut WorkflowUi, spelling: &str) {
    let stroke = bmux_keyboard::parse_key_stroke(spelling).expect("key spelling");
    ui.handle_event(&Event::Key(stroke), Instant::now());
}

fn type_text(ui: &mut WorkflowUi, text: &str) {
    for ch in text.chars() {
        let stroke = bmux_keyboard::KeyStroke::simple(bmux_keyboard::KeyCode::Char(ch));
        ui.handle_event(&Event::Key(stroke), Instant::now());
    }
}

fn mouse(ui: &mut WorkflowUi, kind: MouseEventKind, at: Point) {
    ui.handle_event(&Event::Mouse(MouseEvent::new(kind, at)), Instant::now());
}

fn click(ui: &mut WorkflowUi, at: Point) {
    mouse(ui, MouseEventKind::Down(MouseButton::Left), at);
    mouse(ui, MouseEventKind::Up(MouseButton::Left), at);
}

fn center(rect: Rect) -> Point {
    Point::new(rect.x + rect.width / 2, rect.y + rect.height / 2)
}

/// Every drawn item's hit region under `prefix`, by item.
fn item_regions(hits: &HitMap, prefix: &str) -> BTreeMap<ItemId, Rect> {
    let head = format!("{prefix}.item.");
    hits.regions()
        .iter()
        .filter_map(|region| {
            let id = region.id.as_str().strip_prefix(&head)?.parse().ok()?;
            Some((ItemId(id), region.area))
        })
        .collect()
}

/// The plane item drawn for step `key`.
fn item_of(ui: &WorkflowUi, key: &str) -> ItemId {
    ui.graph()
        .and_then(|graph| graph.plane())
        .and_then(|plane| plane.item_of(&StepKey::from(key)))
        .unwrap_or_else(|| panic!("{key} is placed"))
}

/// Placements by step: layer and rectangle.
fn placements(ui: &WorkflowUi) -> BTreeMap<String, (usize, f64, f64)> {
    ui.graph()
        .and_then(|graph| graph.plane())
        .map(|plane| {
            plane
                .placed
                .iter()
                .map(|p| (p.id.to_string(), (p.layer, p.rect.x, p.rect.y)))
                .collect()
        })
        .unwrap_or_default()
}

async fn running_release(input: Value) -> (std::sync::Arc<EngineHost>, WorkflowUi) {
    let host = EngineHost::new(vec![release()]);
    let mut ui = ui(&host);
    host.submit("release", input).await;
    host.settle().await;
    ui.set_area(Area::Runs, Instant::now());
    settle_ui(&mut ui, Instant::now()).await;
    host.publish().await;
    settle_ui(&mut ui, Instant::now()).await;
    (host, ui)
}

#[tokio::test]
async fn renders_responsively_from_tiny_to_wide() {
    let host = EngineHost::new(vec![release()]);
    let mut ui = ui(&host);
    settle_ui(&mut ui, Instant::now()).await;

    let (buffer, _) = render(&mut ui, (18, 6));
    assert!(text(&buffer).contains("larger"), "{}", text(&buffer));

    let (buffer, _) = render(&mut ui, NARROW);
    let narrow = text(&buffer);
    assert!(
        narrow.contains("List") && narrow.contains("Graph"),
        "{narrow}"
    );
    assert!(narrow.contains("release"), "{narrow}");
    assert!(
        !narrow.contains("Diagnostics"),
        "one page at a time: {narrow}"
    );

    let (buffer, _) = render(&mut ui, MEDIUM);
    let medium = text(&buffer);
    assert!(medium.contains("Workflows"), "{medium}");
    assert!(medium.contains("Outline · release"), "{medium}");
    assert!(medium.contains("Inspector"), "{medium}");

    let (buffer, _) = render(&mut ui, WIDE);
    let wide = text(&buffer);
    for expected in [
        "Discover",
        "Runs",
        "Author",
        "Outline · release",
        "Inspector",
        "build",
    ] {
        assert!(wide.contains(expected), "{expected} in {wide}");
    }
    // Medium stacks the inspector under the list; wide puts it in its own column.
    let row_of = |screen: &str, needle: &str| screen.lines().position(|l| l.contains(needle));
    assert!(row_of(&medium, "Inspector") > row_of(&medium, "Workflows"));
    assert_eq!(row_of(&wide, "Inspector"), row_of(&wide, "Workflows"));
}

#[tokio::test]
async fn loading_stale_and_disconnected_states_are_explicit() {
    let host = EngineHost::new(vec![release()]);
    let mut ui = ui(&host);
    let run = host.submit("release", json!([1])).await;
    ui.set_area(Area::Runs, Instant::now());
    ui.open_run(run);
    let (buffer, _) = render(&mut ui, WIDE);
    assert!(
        text(&buffer).contains("Loading the run"),
        "{}",
        text(&buffer)
    );

    host.settle().await;
    settle_ui(&mut ui, Instant::now()).await;
    host.set_feed_state(&FeedState::Stale {
        reason: "no commits for 30s".into(),
    });
    settle_ui(&mut ui, Instant::now()).await;
    let (buffer, _) = render(&mut ui, WIDE);
    assert!(text(&buffer).contains("run: stale (no commits for 30s)"));

    host.set_feed_state(&FeedState::Disconnected {
        reason: "daemon stopped".into(),
    });
    settle_ui(&mut ui, Instant::now()).await;
    let (buffer, _) = render(&mut ui, WIDE);
    let screen = text(&buffer);
    assert!(
        screen.contains("run: disconnected (daemon stopped)"),
        "{screen}"
    );
    // The last snapshot stays on screen.
    assert!(screen.contains("build"), "{screen}");

    host.set_feed_state(&FeedState::Resynchronizing);
    settle_ui(&mut ui, Instant::now()).await;
    let (buffer, _) = render(&mut ui, WIDE);
    assert!(text(&buffer).contains("run: resynchronizing"));
}

#[tokio::test]
async fn a_growing_run_keeps_existing_nodes_in_place() {
    let (host, mut ui) = running_release(json!([1, 2, 3, 4, 5, 6])).await;
    render(&mut ui, WIDE);
    let mut before = placements(&ui);
    let mut before_ids: BTreeMap<String, ItemId> = before
        .keys()
        .map(|k| (k.clone(), item_of(&ui, k)))
        .collect();
    // The whole plan is on the plane from the start: steps that have not started, and the
    // map's body standing in for its elements.
    for key in ["build", "fan", "fan/check", "approve"] {
        assert!(before.contains_key(key), "{key} is outlined: {before:?}");
    }
    let mut grew = false;
    for _ in 0..5 {
        host.advance(1000).await;
        settle_ui(&mut ui, Instant::now()).await;
        render(&mut ui, WIDE);
        let after = placements(&ui);
        grew |= after.keys().any(|key| !before.contains_key(key));
        // Only the map's outlined body leaves, once the elements replace it.
        let left: Vec<String> = before
            .keys()
            .filter(|key| !after.contains_key(*key))
            .cloned()
            .collect();
        for key in &left {
            assert_eq!(key, "fan/check", "only the outlined body leaves: {after:?}");
            assert!(after.keys().any(|k| k.starts_with("fan[")), "{after:?}");
            before.remove(key);
        }
        for (key, (layer, _, _)) in &before {
            let (new_layer, _, _) = after[key];
            assert_eq!(*layer, new_layer, "{key} keeps its layer");
            assert_eq!(before_ids[key], item_of(&ui, key), "{key} keeps its id");
        }
        // Nodes placed before keep their order across the flow in each layer.
        let order = |placed: &BTreeMap<String, (usize, f64, f64)>, layer: usize| {
            let mut keys: Vec<(&String, f64)> = placed
                .iter()
                .filter(|(k, (l, _, _))| *l == layer && before.contains_key(*k))
                .map(|(k, (_, _, y))| (k, *y))
                .collect();
            keys.sort_by(|a, b| a.1.total_cmp(&b.1));
            keys.into_iter().map(|(k, _)| k.clone()).collect::<Vec<_>>()
        };
        for layer in before.values().map(|(l, _, _)| *l) {
            assert_eq!(order(&before, layer), order(&after, layer));
        }
        before_ids = after.keys().map(|k| (k.clone(), item_of(&ui, k))).collect();
        before = after;
    }
    assert!(grew, "map elements appeared as the run progressed");
    assert!(before.keys().any(|k| k.starts_with("fan[")), "{before:?}");
}

#[tokio::test]
async fn hit_regions_agree_with_what_is_painted() {
    let (_host, mut ui) = running_release(json!([1, 2])).await;
    for size in [WIDE, MEDIUM] {
        let (buffer, hits) = render(&mut ui, size);
        let viewport = ui.plane_viewport().expect("the plane is placed");
        let regions = item_regions(&hits, "workflows.run");
        assert!(!regions.is_empty(), "items register hit regions");
        let graph = ui.graph().expect("a run is open");
        for (item, rect) in &regions {
            // Inside the plane, on cells the item painted, and hit tested back to it.
            assert!(
                viewport.contains(Point::new(rect.x, rect.y)),
                "{rect:?} in {viewport:?}"
            );
            let painted = (rect.y..rect.y + rect.height).any(|y| {
                (rect.x..rect.x + rect.width).any(|x| {
                    buffer
                        .get(Point::new(x, y))
                        .is_some_and(|c| c.symbol.as_str() != " ")
                })
            });
            assert!(painted, "region {rect:?} covers painted cells");
            let at = center(*rect);
            assert_eq!(
                graph
                    .controller
                    .item_at(&graph.state, &graph.input_context(), at.x, at.y),
                Some(*item)
            );
        }
        // A click on a region selects exactly that item.
        let selected = ui.graph().unwrap().selected_item();
        let (item, rect) = regions
            .iter()
            .find(|(i, _)| Some(**i) != selected)
            .map(|(i, r)| (*i, *r))
            .unwrap();
        click(&mut ui, center(rect));
        assert_eq!(ui.graph().unwrap().selected_item(), Some(item));
        assert_eq!(ui.focus(), Pane::Plane);
    }
}

#[tokio::test]
async fn clusters_fold_into_summaries_and_unfold() {
    let (host, mut ui) = running_release(json!([1, 2, 3])).await;
    // The build step finishes and the map starts its first two elements.
    host.advance(1000).await;
    settle_ui(&mut ui, Instant::now()).await;
    render(&mut ui, WIDE);
    let member = item_of(&ui, "fan[0]");
    let (_, hits) = render(&mut ui, WIDE);
    let rect = item_regions(&hits, "workflows.run")[&member];
    click(&mut ui, center(rect));
    key(&mut ui, "space");
    let graph = ui.graph().unwrap();
    assert!(graph.folded().contains(&StepKey::from("fan")));
    assert_eq!(
        graph.selection(),
        Some(&Selection::Cluster(StepKey::from("fan")))
    );
    let fold_item = graph.selected_item().expect("the fold is placed");
    let fold = graph.plane().unwrap().fold(fold_item).expect("a fold");
    // Both started elements and the steps inside their bodies.
    assert!(fold.members.contains(&StepKey::from("fan[0]")));
    assert!(fold.members.contains(&StepKey::from("fan[1]")));
    assert!(
        fold.members
            .iter()
            .any(|m| m.as_str().starts_with("fan[0]/")),
        "{:?}",
        fold.members
    );
    let (buffer, _) = render(&mut ui, WIDE);
    assert!(text(&buffer).contains("fan ×2"), "{}", text(&buffer));

    key(&mut ui, "space");
    let graph = ui.graph().unwrap();
    assert!(graph.folded().is_empty());
    assert_eq!(
        graph.selection(),
        Some(&Selection::Node(StepKey::from("fan[0]")))
    );
    assert!(
        graph
            .plane()
            .unwrap()
            .fold(item_of(&ui, "fan[0]"))
            .is_none()
    );
}

#[tokio::test]
async fn keyboard_moves_the_selection_along_the_graph() {
    let (_host, mut ui) = running_release(json!([1])).await;
    render(&mut ui, WIDE);
    key(&mut ui, "tab");
    assert_eq!(ui.focus(), Pane::Plane);
    let build = item_of(&ui, "build");
    let (_, hits) = render(&mut ui, WIDE);
    click(
        &mut ui,
        center(item_regions(&hits, "workflows.run")[&build]),
    );
    assert_eq!(ui.graph().unwrap().selected_item(), Some(build));
    key(&mut ui, "l");
    let selected = ui.graph().unwrap().selection().cloned();
    assert_eq!(selected, Some(Selection::Node(StepKey::from("fan"))));
    key(&mut ui, "h");
    assert_eq!(ui.graph().unwrap().selected_item(), Some(build));
    key(&mut ui, "enter");
    assert_eq!(ui.focus(), Pane::Inspector);
    key(&mut ui, "escape");
    assert_eq!(ui.focus(), Pane::List);
    key(&mut ui, "]");
    assert_eq!(ui.area(), Area::Author);
    key(&mut ui, "1");
    assert_eq!(ui.area(), Area::Discover);
}

#[tokio::test]
async fn inspector_actions_reach_the_host_with_exact_targets() {
    let (host, mut ui) = running_release(json!([1])).await;
    // build, then the single map element, then the approval gate opens.
    host.advance(1000).await;
    host.advance(1000).await;
    settle_ui(&mut ui, Instant::now()).await;
    let run = ui.open_run_id().cloned().expect("open run");
    let snapshot = host.snapshot(&run).await.unwrap();
    assert_eq!(snapshot.gates.len(), 1, "{:?}", snapshot.graph.nodes);
    let gate_task = snapshot.gates[0].task;

    render(&mut ui, WIDE);
    let approve = item_of(&ui, "approve");
    let (_, hits) = render(&mut ui, WIDE);
    click(
        &mut ui,
        center(item_regions(&hits, "workflows.run")[&approve]),
    );
    // Inspector, Signals tab: the gate's heading, then Approve.
    key(&mut ui, "tab");
    for _ in 0..3 {
        key(&mut ui, "l");
    }
    let (buffer, _) = render(&mut ui, WIDE);
    assert!(text(&buffer).contains("▸ Approve"), "{}", text(&buffer));
    key(&mut ui, "j");
    key(&mut ui, "enter");
    settle_ui(&mut ui, Instant::now()).await;
    let expected = SignalTarget {
        run: run.clone(),
        task: TaskTarget::Task(gate_task),
        key: SignalKey::new("approval", "approve"),
    };
    assert!(
        host.calls()
            .contains(&Call::Signal(expected, approval_value(true))),
        "{:?}",
        host.calls()
    );
    host.settle().await;
    settle_ui(&mut ui, Instant::now()).await;
    assert_eq!(
        host.snapshot(&run).await.unwrap().summary.status,
        RunStatus::Completed
    );

    // The run's own actions take the run as their target.
    let other = host.submit("release", json!([1])).await;
    host.settle().await;
    ui.open_run(other.clone());
    host.publish().await;
    settle_ui(&mut ui, Instant::now()).await;
    key(&mut ui, "shift+x");
    settle_ui(&mut ui, Instant::now()).await;
    assert!(
        host.calls()
            .contains(&Call::Abort(AbortTarget::Run { run: other }))
    );
}

#[tokio::test]
async fn the_launch_form_keeps_rejected_values() {
    let mut definition = Workflow::new("deploy", vec![sleep("ship", 10)]);
    definition.input = Some(bcode_workflow_ui::models::Schema(json!({
        "type": "object",
        "required": ["branch"],
        "properties": {"branch": {"type": "string"}, "replicas": {"type": "integer"}}
    })));
    let host = EngineHost::new(vec![definition]);
    let mut ui = ui(&host);
    settle_ui(&mut ui, Instant::now()).await;
    render(&mut ui, WIDE);
    key(&mut ui, "r");
    assert!(ui.modal().is_some());
    type_text(&mut ui, "main");
    key(&mut ui, "tab");
    type_text(&mut ui, "many");
    key(&mut ui, "enter");
    let form = ui.modal().unwrap().form();
    assert!(form.fields[1].error.is_some(), "replicas must be a number");
    assert_eq!(form.fields[1].text(), "many");
    assert!(host.calls().is_empty(), "nothing was sent");

    // Fix the value; the host rejects the input, and everything typed stays.
    key(&mut ui, "ctrl+u");
    for _ in 0..4 {
        key(&mut ui, "backspace");
    }
    type_text(&mut ui, "3");
    *host.reject_input.lock().unwrap() = Some("deploy".into());
    key(&mut ui, "enter");
    settle_ui(&mut ui, Instant::now()).await;
    let form = ui.modal().expect("the form stays open").form();
    assert_eq!(form.error.as_deref(), Some("deploy rejected the input"));
    assert_eq!(form.fields[0].text(), "main");
    assert_eq!(form.fields[1].text(), "3");
    let (buffer, _) = render(&mut ui, WIDE);
    assert!(text(&buffer).contains("deploy rejected the input"));

    *host.reject_input.lock().unwrap() = None;
    key(&mut ui, "enter");
    settle_ui(&mut ui, Instant::now()).await;
    assert!(ui.modal().is_none());
    assert_eq!(ui.area(), Area::Runs);
    assert!(ui.open_run_id().is_some());
    let starts: Vec<StartRun> = host
        .calls()
        .into_iter()
        .filter_map(|c| match c {
            Call::Start(s) => Some(s),
            _ => None,
        })
        .collect();
    assert_eq!(
        starts.last().unwrap(),
        &StartRun {
            definition: "deploy".into(),
            input: json!({"branch": "main", "replicas": 3}),
            pre_approved_tools: Vec::new(),
        }
    );
}

#[tokio::test]
async fn shadowed_and_ambiguous_entries_cannot_start() {
    for readiness in [
        Readiness::Shadowed,
        Readiness::Ambiguous,
        Readiness::Invalid,
    ] {
        let host = EngineHost::new(vec![Workflow::new("deploy", vec![sleep("ship", 10)])]);
        host.catalog.lock().unwrap()[0].readiness = readiness;
        let mut ui = ui(&host);
        settle_ui(&mut ui, Instant::now()).await;
        let (buffer, _) = render(&mut ui, WIDE);
        let painted = text(&buffer);
        assert!(painted.contains(readiness.as_str()), "{painted}");
        assert!(!painted.contains("Start a run"), "{painted}");
        key(&mut ui, "r");
        assert!(
            ui.modal().is_none(),
            "{readiness:?} must not open the launch form"
        );
        let (buffer, _) = render(&mut ui, WIDE);
        assert!(
            text(&buffer).contains(&format!(
                "deploy cannot start: it is {}",
                readiness.as_str()
            )),
            "{readiness:?}"
        );
        // The runnable filter hides it; the problems filter shows it.
        key(&mut ui, "f");
        let (buffer, _) = render(&mut ui, WIDE);
        assert!(
            text(&buffer).contains("Select a workflow."),
            "{readiness:?}"
        );
        key(&mut ui, "f");
        let (buffer, _) = render(&mut ui, WIDE);
        assert!(
            !text(&buffer).contains("Select a workflow."),
            "{readiness:?}"
        );
        assert!(host.calls().is_empty(), "nothing was sent");
    }
}

#[tokio::test]
async fn editing_round_trips_into_the_workflow_model() {
    let host = EngineHost::new(vec![release()]);
    let mut ui = ui(&host);
    settle_ui(&mut ui, Instant::now()).await;
    render(&mut ui, WIDE);
    key(&mut ui, "e");
    assert_eq!(ui.area(), Area::Author);
    // Add a step, make it need `approve`, give it a prompt, remove `build`, save.
    key(&mut ui, "a");
    key(&mut ui, "e");
    let form = ui.modal().expect("the step form").form();
    let needs = form.fields.iter().position(|f| f.id == "needs").unwrap();
    let prompt = form.fields.iter().position(|f| f.id == "prompt").unwrap();
    for _ in 0..needs {
        key(&mut ui, "tab");
    }
    type_text(&mut ui, "approve");
    for _ in needs..prompt {
        key(&mut ui, "tab");
    }
    type_text(&mut ui, "summarize 発表 🚀");
    key(&mut ui, "enter");
    assert!(ui.modal().is_none());

    let build = item_of(&ui, "build");
    let (_, hits) = render(&mut ui, WIDE);
    click(
        &mut ui,
        center(item_regions(&hits, "workflows.author")[&build]),
    );
    key(&mut ui, "x");

    // Drag `approve` somewhere else: it stays pinned there across the next relayout.
    let (_, hits) = render(&mut ui, WIDE);
    let approve = item_of(&ui, "approve");
    let from = center(item_regions(&hits, "workflows.author")[&approve]);
    let to = Point::new(from.x.saturating_sub(6), from.y + 6);
    mouse(&mut ui, MouseEventKind::Down(MouseButton::Left), from);
    mouse(
        &mut ui,
        MouseEventKind::Drag(MouseButton::Left),
        Point::new(from.x - 2, from.y + 2),
    );
    mouse(&mut ui, MouseEventKind::Drag(MouseButton::Left), to);
    mouse(&mut ui, MouseEventKind::Up(MouseButton::Left), to);
    let graph = ui.graph().unwrap();
    let pinned = graph.pins().get(&StepKey::from("approve")).copied();
    assert!(pinned.is_some(), "the dropped step is pinned");
    let rect = graph.plane().unwrap().index.rect(approve).unwrap();
    assert_eq!((rect.x, rect.y), pinned.unwrap());

    key(&mut ui, "ctrl+s");
    settle_ui(&mut ui, Instant::now()).await;
    let saved = host
        .calls()
        .into_iter()
        .find_map(|call| match call {
            Call::Save(path, workflow) => Some((path, *workflow)),
            _ => None,
        })
        .expect("saved");
    assert_eq!(
        saved.0.as_deref(),
        Some(std::path::Path::new("workflows/release.workflow.toml"))
    );
    let keys: Vec<&str> = saved.1.steps.iter().map(|s| s.key.as_str()).collect();
    assert_eq!(keys, ["fan", "approve", "step"]);
    assert!(saved.1.steps[0].needs.is_empty(), "build left fan's needs");
    let step: &Step = &saved.1.steps[2];
    assert_eq!(step.needs, ["approve"]);
    match &step.kind {
        bcode_workflow_ui::models::StepKind::Agent(agent) => {
            assert_eq!(agent.prompt, "summarize 発表 🚀");
        }
        other => panic!("an agent step, not {other:?}"),
    }
    let (buffer, _) = render(&mut ui, WIDE);
    assert!(text(&buffer).contains("Saved workflows/release.workflow.toml"));
}

/// The editor open on `release`, with a step added, beside a second workflow `deploy`.
async fn edited_release() -> (std::sync::Arc<EngineHost>, WorkflowUi) {
    let host = EngineHost::new(vec![release(), Workflow::new("deploy", Vec::new())]);
    let mut ui = ui(&host);
    settle_ui(&mut ui, Instant::now()).await;
    key(&mut ui, "e");
    key(&mut ui, "a");
    assert!(ui.has_unsaved_changes());
    (host, ui)
}

fn authored(ui: &WorkflowUi) -> &str {
    &ui.authored().expect("a definition is open").name
}

#[tokio::test]
async fn unsaved_edits_are_lost_only_when_the_user_says_so() {
    let (_host, mut ui) = edited_release().await;
    // Anything but the discard key keeps the edits, also a click.
    for answer in ["escape", "q", "n", "enter"] {
        key(&mut ui, "q");
        let (buffer, _) = render(&mut ui, WIDE);
        let painted = text(&buffer);
        assert!(painted.contains("release has unsaved changes"), "{painted}");
        assert!(painted.contains("discard"), "{painted}");
        key(&mut ui, answer);
        let (buffer, _) = render(&mut ui, WIDE);
        assert!(!text(&buffer).contains("has unsaved changes"), "{answer}");
        assert!(!ui.wants_exit() && ui.has_unsaved_changes(), "{answer}");
    }
    key(&mut ui, "q");
    click(&mut ui, Point::new(5, 5));
    assert!(!ui.wants_exit() && ui.has_unsaved_changes());

    // Opening another definition asks too.
    let steps = ui.authored().expect("open").steps.len();
    for stroke in ["1", "escape", "down", "e"] {
        key(&mut ui, stroke);
    }
    assert_eq!(ui.area(), Area::Discover);
    key(&mut ui, "escape");
    assert_eq!(authored(&ui), "release");
    assert_eq!(ui.authored().expect("open").steps.len(), steps);
    key(&mut ui, "e");
    key(&mut ui, "d");
    assert_eq!((ui.area(), authored(&ui)), (Area::Author, "deploy"));
    assert!(!ui.has_unsaved_changes());

    key(&mut ui, "a");
    key(&mut ui, "q");
    key(&mut ui, "d");
    assert!(ui.wants_exit());
}

#[tokio::test]
async fn edits_made_while_a_save_runs_stay_unsaved() {
    let (host, mut ui) = edited_release().await;
    let (finish, gate) = tokio::sync::oneshot::channel();
    *host.hold_save.lock().unwrap() = Some(gate);
    key(&mut ui, "ctrl+s");
    settle_ui(&mut ui, Instant::now()).await;
    key(&mut ui, "a");
    key(&mut ui, "ctrl+s");
    let saves = |host: &EngineHost| {
        host.calls()
            .into_iter()
            .filter(|call| matches!(call, Call::Save(..)))
            .count()
    };
    assert_eq!(saves(&host), 1, "one save at a time");
    finish.send(()).expect("the save waits");
    settle_ui(&mut ui, Instant::now()).await;
    assert!(
        ui.toast()
            .is_some_and(|toast| toast.text.starts_with("Saved"))
    );
    assert!(ui.has_unsaved_changes(), "the second step is not saved");
    key(&mut ui, "ctrl+s");
    settle_ui(&mut ui, Instant::now()).await;
    assert_eq!(saves(&host), 2);
    assert!(!ui.has_unsaved_changes());
}

#[tokio::test]
async fn the_question_stays_until_its_answer_when_a_save_ends() {
    let (host, mut ui) = edited_release().await;
    for (answer, leaves) in [("escape", false), ("d", true)] {
        let (finish, gate) = tokio::sync::oneshot::channel();
        *host.hold_save.lock().unwrap() = Some(gate);
        key(&mut ui, "a");
        // In Runs, `d` denies what is selected.
        for stroke in ["ctrl+s", "2", "q"] {
            key(&mut ui, stroke);
        }
        assert_eq!(ui.area(), Area::Runs);
        finish.send(()).expect("the save waits");
        settle_ui(&mut ui, Instant::now()).await;
        assert!(!ui.has_unsaved_changes());
        let (buffer, _) = render(&mut ui, WIDE);
        let painted = text(&buffer);
        assert!(painted.contains("release is saved now"), "{painted}");
        assert!(painted.contains("any other key stays"), "{painted}");
        key(&mut ui, answer);
        assert_eq!(ui.wants_exit(), leaves, "{answer}");
        key(&mut ui, "3");
    }
}

#[tokio::test]
async fn a_late_save_says_nothing_about_a_definition_opened_since() {
    let (host, mut ui) = edited_release().await;
    let (finish, gate) = tokio::sync::oneshot::channel();
    *host.hold_save.lock().unwrap() = Some(gate);
    key(&mut ui, "ctrl+s");
    for stroke in ["1", "escape", "down", "e", "d"] {
        key(&mut ui, stroke);
    }
    assert_eq!(authored(&ui), "deploy");
    key(&mut ui, "a");
    finish.send(()).expect("the save waits");
    settle_ui(&mut ui, Instant::now()).await;
    assert!(ui.has_unsaved_changes());
    key(&mut ui, "ctrl+s");
    settle_ui(&mut ui, Instant::now()).await;
    let paths: Vec<_> = host
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Save(path, workflow) => Some((path, workflow.name)),
            _ => None,
        })
        .collect();
    assert_eq!(
        paths,
        ["release", "deploy"].map(|name| (
            Some(format!("workflows/{name}.workflow.toml").into()),
            name.to_owned()
        ))
    );
}

#[tokio::test]
async fn wide_and_combining_step_names_render_and_hit_test() {
    let workflow = Workflow::new(
        "国際化",
        vec![
            sleep("構築ステップ", 1000),
            wait("🚀発射", "approval").with_needs(["構築ステップ"]),
            sleep("e\u{301}tape", 10).with_needs(["🚀発射"]),
        ],
    );
    let host = EngineHost::new(vec![workflow]);
    let mut ui = ui(&host);
    settle_ui(&mut ui, Instant::now()).await;
    for size in [WIDE, MEDIUM, NARROW, (30, 10)] {
        let (buffer, hits) = render(&mut ui, size);
        let screen = text(&buffer);
        if size == WIDE {
            assert!(screen.contains("国際化"), "{screen}");
            assert!(screen.contains("構築"), "{screen}");
            assert!(screen.contains("🚀"), "{screen}");
        }
        let regions = item_regions(&hits, "workflows.outline");
        if let (Some(graph), Some(viewport)) = (ui.graph(), ui.plane_viewport()) {
            for (item, rect) in &regions {
                assert!(viewport.contains(Point::new(rect.x, rect.y)));
                assert!(rect.x + rect.width <= viewport.x + viewport.width);
                let at = center(*rect);
                assert_eq!(
                    graph
                        .controller
                        .item_at(&graph.state, &graph.input_context(), at.x, at.y),
                    Some(*item)
                );
            }
        }
    }
}

#[tokio::test]
async fn resizing_moves_the_plane_and_leaves_no_stale_regions() {
    let (_host, mut ui) = running_release(json!([1, 2])).await;
    let (_, wide_hits) = render(&mut ui, WIDE);
    let wide = ui.plane_viewport().unwrap();
    assert!(!item_regions(&wide_hits, "workflows.run").is_empty());

    let (_, hits) = render(&mut ui, MEDIUM);
    let medium = ui.plane_viewport().unwrap();
    assert_ne!(wide, medium);
    for rect in item_regions(&hits, "workflows.run").values() {
        assert!(medium.contains(Point::new(rect.x, rect.y)));
        assert!(rect.x + rect.width <= medium.x + medium.width);
        assert!(rect.y + rect.height <= medium.y + medium.height);
    }

    // Narrow pages: the list page draws no plane and registers no plane regions.
    key(&mut ui, "escape");
    let (_, hits) = render(&mut ui, NARROW);
    assert_eq!(ui.focus(), Pane::List);
    assert!(ui.plane_viewport().is_none());
    assert!(item_regions(&hits, "workflows.run").is_empty());
    key(&mut ui, "tab");
    let (_, hits) = render(&mut ui, NARROW);
    let narrow = ui.plane_viewport().expect("the graph page");
    for rect in item_regions(&hits, "workflows.run").values() {
        assert!(narrow.contains(Point::new(rect.x, rect.y)));
    }
    let (_, hits) = render(&mut ui, (18, 6));
    assert!(ui.plane_viewport().is_none());
    assert!(item_regions(&hits, "workflows.run").is_empty());
}

#[tokio::test]
async fn a_second_click_on_an_inspector_row_runs_its_action() {
    let host = EngineHost::new(vec![release()]);
    let mut ui = ui(&host);
    settle_ui(&mut ui, Instant::now()).await;
    let (buffer, _) = render(&mut ui, WIDE);
    let screen = text(&buffer);
    let (row, line) = screen
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("▸ Copy name"))
        .expect("the copy row is shown");
    let column = line
        .find("▸ Copy name")
        .map(|byte| line[..byte].chars().count())
        .unwrap();
    let at = Point::new(
        u16::try_from(column + 3).unwrap(),
        u16::try_from(row).unwrap(),
    );
    click(&mut ui, at);
    assert!(host.calls().is_empty(), "the first click only selects");
    render(&mut ui, WIDE);
    click(&mut ui, at);
    assert_eq!(host.calls(), vec![Call::Copy("release".into())]);
}

#[tokio::test]
async fn connecting_two_steps_on_the_plane_adds_a_need() {
    let workflow = Workflow::new("pair", vec![sleep("first", 10), sleep("second", 10)]);
    let host = EngineHost::new(vec![workflow]);
    let mut ui = ui(&host);
    settle_ui(&mut ui, Instant::now()).await;
    render(&mut ui, WIDE);
    key(&mut ui, "e");
    let (_, hits) = render(&mut ui, WIDE);
    let first = item_of(&ui, "first");
    let second = item_of(&ui, "second");
    let regions = item_regions(&hits, "workflows.author");
    // Hover the upstream step so its ports are drawn, then drag from its output port.
    mouse(&mut ui, MouseEventKind::Move, center(regions[&first]));
    let (_, hits) = render(&mut ui, WIDE);
    let port = hits
        .regions()
        .iter()
        .find(|r| r.id.as_str() == format!("workflows.author.port.out.{}", first.0))
        .map(|r| r.area)
        .expect("the hovered step's output port is drawn");
    let target = center(item_regions(&hits, "workflows.author")[&second]);
    mouse(
        &mut ui,
        MouseEventKind::Down(MouseButton::Left),
        center(port),
    );
    mouse(&mut ui, MouseEventKind::Drag(MouseButton::Left), target);
    mouse(&mut ui, MouseEventKind::Up(MouseButton::Left), target);
    let workflow = ui.authored().expect("editing");
    assert_eq!(workflow.steps[1].needs, ["first"], "{:?}", ui.toast());
    // The new link is laid out: `second` now follows `first`.
    let placed = placements(&ui);
    assert!(placed["second"].0 > placed["first"].0, "{placed:?}");
}

#[tokio::test]
async fn the_session_tab_glances_at_the_agent_session_while_it_shows() {
    use bcode_workflow_ui::ui_models::{
        SessionActivity, SessionGlance, SessionMessage, SessionRole,
    };

    let host = EngineHost::new(vec![release()]);
    host.sessions
        .lock()
        .unwrap()
        .insert("build".into(), "session-1".into());
    *host.glance.lock().unwrap() = SessionGlance {
        session: String::new(),
        activity: SessionActivity::Running,
        messages: vec![
            SessionMessage {
                role: SessionRole::User,
                text: "Build it.".into(),
                streaming: false,
            },
            SessionMessage {
                role: SessionRole::Assistant,
                text: "Compiling the crate".into(),
                streaming: true,
            },
        ],
    };
    let mut ui = ui(&host);
    host.submit("release", json!([1])).await;
    host.settle().await;
    ui.set_area(Area::Runs, Instant::now());
    settle_ui(&mut ui, Instant::now()).await;
    host.publish().await;
    settle_ui(&mut ui, Instant::now()).await;

    render(&mut ui, WIDE);
    let build = item_of(&ui, "build");
    let (_, hits) = render(&mut ui, WIDE);
    click(
        &mut ui,
        center(item_regions(&hits, "workflows.run")[&build]),
    );
    settle_ui(&mut ui, Instant::now()).await;
    assert!(
        !host.calls().contains(&Call::Glance("session-1".into())),
        "no glance while the tab is hidden"
    );
    key(&mut ui, "tab");
    for _ in 0..4 {
        key(&mut ui, "l");
    }
    for _ in 0..3 {
        settle_ui(&mut ui, Instant::now()).await;
    }
    let (buffer, _) = render(&mut ui, WIDE);
    let screen = text(&buffer);
    assert!(screen.contains("now: running"), "{screen}");
    assert!(screen.contains("prompt › Build it."), "{screen}");
    assert!(screen.contains("agent › Compiling the crate …"), "{screen}");
    let glances = |host: &EngineHost| {
        host.calls()
            .iter()
            .filter(|call| matches!(call, Call::Glance(_)))
            .count()
    };
    assert_eq!(glances(&host), 1);

    // While the tab shows the session, the glance is refreshed.
    host.glance.lock().unwrap().activity = SessionActivity::Idle;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        settle_ui(&mut ui, Instant::now()).await;
        let (buffer, _) = render(&mut ui, WIDE);
        if text(&buffer).contains("now: idle") {
            break;
        }
        assert!(Instant::now() < deadline, "the glance was never refreshed");
    }
    assert_eq!(glances(&host), 2);
}

#[tokio::test]
async fn a_step_blocked_on_a_person_is_marked_and_its_permission_decided_from_the_ui() {
    use bcode_workflow_ui::ui_models::{PersonRequest, PersonRequestKind, PersonWait};

    let host = EngineHost::new(vec![release()]);
    host.sessions
        .lock()
        .unwrap()
        .insert("build".into(), "session-1".into());
    host.blocked
        .lock()
        .unwrap()
        .insert("build".into(), PersonWait::Permission);
    let permission = |id: &str, summary: &str| PersonRequest {
        id: format!("perm:{id}"),
        source_id: id.into(),
        kind: PersonRequestKind::Permission,
        session_id: "session-1".into(),
        summary: summary.into(),
        can_remember: true,
        commands: Vec::new(),
    };
    *host.requests.lock().unwrap() = vec![
        permission("perm-1", "workflow.spawn: review"),
        permission("perm-2", "shell: cargo test"),
    ];
    let mut ui = ui(&host);
    host.submit("release", json!([1])).await;
    host.settle().await;
    ui.set_area(Area::Runs, Instant::now());
    settle_ui(&mut ui, Instant::now()).await;
    host.publish().await;
    settle_ui(&mut ui, Instant::now()).await;

    // The run list counts it beside the gates, and the node says what it needs.
    render(&mut ui, WIDE);
    let (buffer, _) = render(&mut ui, WIDE);
    let screen = text(&buffer);
    assert!(screen.contains("release ⚠1"), "{screen}");
    assert!(screen.contains("⚠ build"), "{screen}");

    // Selecting it reads its requests and offers their decisions.
    let build = item_of(&ui, "build");
    let (_, hits) = render(&mut ui, WIDE);
    click(
        &mut ui,
        center(item_regions(&hits, "workflows.run")[&build]),
    );
    for _ in 0..3 {
        settle_ui(&mut ui, Instant::now()).await;
    }
    assert!(host.calls().contains(&Call::Requests("session-1".into())));
    let (buffer, _) = render(&mut ui, WIDE);
    let screen = text(&buffer);
    assert!(screen.contains("blocked on a person"), "{screen}");
    assert!(screen.contains("workflow.spawn: review"), "{screen}");
    assert!(screen.contains("▸ Approve and remember"), "{screen}");
    assert!(screen.contains("▸ Open the inbox"), "{screen}");

    // `a` approves the first pending permission through the host, `m` remembers, `d` denies.
    key(&mut ui, "a");
    settle_ui(&mut ui, Instant::now()).await;
    assert!(
        host.calls().contains(&Call::Decide {
            permission_id: "perm-1".into(),
            approved: true,
            remember: false,
        }),
        "{:?}",
        host.calls()
    );
    for _ in 0..3 {
        settle_ui(&mut ui, Instant::now()).await;
    }
    key(&mut ui, "d");
    settle_ui(&mut ui, Instant::now()).await;
    assert!(
        host.calls().contains(&Call::Decide {
            permission_id: "perm-2".into(),
            approved: false,
            remember: false,
        }),
        "{:?}",
        host.calls()
    );
    key(&mut ui, "shift+i");
    settle_ui(&mut ui, Instant::now()).await;
    assert!(host.calls().contains(&Call::OpenInbox));

    // When the wait ends, the marker and the count go.
    host.blocked.lock().unwrap().clear();
    host.publish().await;
    settle_ui(&mut ui, Instant::now()).await;
    let (buffer, _) = render(&mut ui, WIDE);
    let screen = text(&buffer);
    assert!(!screen.contains("⚠ build"), "{screen}");
    assert!(!screen.contains("⚠1"), "{screen}");
}

/// The title row of pane `pane` (`List`, `Plane` or `Inspector`), if it is drawn.
fn title(hits: &HitMap, pane: &str) -> Option<Rect> {
    let id = format!("workflows.panels.{pane}.title");
    hits.regions()
        .iter()
        .find(|region| region.id.as_str() == id)
        .map(|region| region.area)
}

fn title_point(hits: &HitMap, pane: &str) -> Point {
    let area = title(hits, pane).unwrap_or_else(|| panic!("{pane} title"));
    Point::new(area.x + 1, area.y)
}

#[tokio::test]
async fn pressing_a_pane_focuses_it_in_every_panel_layout() {
    let (_host, mut ui) = running_release(json!([1])).await;
    for size in [WIDE, MEDIUM] {
        for (name, pane) in [
            ("List", Pane::List),
            ("Inspector", Pane::Inspector),
            ("Plane", Pane::Plane),
        ] {
            let (_, hits) = render(&mut ui, size);
            click(&mut ui, title_point(&hits, name));
            assert_eq!(ui.focus(), pane, "{size:?} {name}");
        }
    }
}

#[tokio::test]
async fn panes_move_stack_and_close() {
    let (_host, mut ui) = running_release(json!([1])).await;
    // `ctrl+w H` moves the focused inspector left of the plane.
    let (_, hits) = render(&mut ui, WIDE);
    click(&mut ui, title_point(&hits, "Inspector"));
    key(&mut ui, "ctrl+w");
    key(&mut ui, "shift+h");
    let (_, hits) = render(&mut ui, WIDE);
    assert!(title_point(&hits, "Inspector").x < title_point(&hits, "Plane").x);

    // Dragging the list's title onto the inspector's stacks them behind tabs.
    let from = title_point(&hits, "List");
    let to = title_point(&hits, "Inspector");
    mouse(&mut ui, MouseEventKind::Down(MouseButton::Left), from);
    mouse(
        &mut ui,
        MouseEventKind::Drag(MouseButton::Left),
        Point::new(from.x + 3, from.y),
    );
    mouse(&mut ui, MouseEventKind::Drag(MouseButton::Left), to);
    mouse(&mut ui, MouseEventKind::Up(MouseButton::Left), to);
    let (buffer, hits) = render(&mut ui, WIDE);
    let screen = text(&buffer);
    let titles = screen.lines().nth(1).unwrap_or_default();
    assert!(
        titles.contains("Inspector") && titles.contains("Runs"),
        "{screen}"
    );
    assert!(!screen.contains("Overview"), "one tab shows: {screen}");
    assert_eq!(ui.focus(), Pane::List);

    // Closing the list leaves the inspector, and focus cycles over the open panes only.
    let close = hits
        .regions()
        .iter()
        .find(|region| region.id.as_str() == "workflows.panels.List.action.close")
        .map(|region| region.area)
        .expect("close control");
    click(&mut ui, Point::new(close.x, close.y));
    let (buffer, hits) = render(&mut ui, WIDE);
    assert!(title(&hits, "List").is_none(), "{}", text(&buffer));
    assert!(text(&buffer).contains("Overview"), "{}", text(&buffer));
    assert_eq!(ui.focus(), Pane::Plane);
    key(&mut ui, "tab");
    assert_eq!(ui.focus(), Pane::Inspector);
    key(&mut ui, "tab");
    assert_eq!(ui.focus(), Pane::Plane);
}
