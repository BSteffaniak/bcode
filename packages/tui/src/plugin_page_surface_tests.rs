//! Page surfaces against the simulator backend with scripts: the page replaces the surface's
//! own rendering, clicks and keys reach the page, and what the page sends reaches the surface.

use std::sync::Mutex;

use bcode_plugin_sdk::tui::{PluginTask, PluginTuiPageSurface};
use bmux_tui::buffer::Buffer;
use bmux_tui::event::{MouseButton, MouseEvent};
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Point;

use super::*;

const PAGE: &str = "<p id=out>idle</p><button onclick=\"bcode.send({choice: 'b'}); document.getElementById('out').textContent = 'sent';\">Choose</button>";

#[derive(Default)]
struct Host;

impl PluginTuiHost for Host {
    fn spawn(&self, _: PluginTask) {}
    fn spawn_blocking(&self, _: Box<dyn FnOnce() + Send + 'static>) {}
    fn request_redraw(&self) {}
}

struct Stub {
    page: Option<bcode_session_view_models::pages::PageRef>,
    messages: Arc<Mutex<Vec<PluginTuiPageMessage>>>,
}

impl PluginTuiSurface for Stub {
    fn page_surface(&self) -> Option<PluginTuiPageSurface> {
        self.page.clone().map(|page| PluginTuiPageSurface { page })
    }

    fn page_message(
        &mut self,
        message: &PluginTuiPageMessage,
        _host: &dyn PluginTuiHost,
    ) -> PluginTuiAction {
        self.messages.lock().unwrap().push(message.clone());
        PluginTuiAction::Redraw
    }

    fn id(&self) -> &'static str {
        "stub"
    }

    fn title(&self) -> &'static str {
        "Stub"
    }

    fn render(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        frame.write_line(
            LocalRect::terminal(Rect::new(area.x, area.y, area.width, 1)),
            &bmux_tui::prelude::Line::from("native fallback"),
        );
    }

    fn handle_event(&mut self, _event: &Event, _host: &dyn PluginTuiHost) -> PluginTuiAction {
        PluginTuiAction::Close { outcome: None }
    }
}

fn page() -> bcode_session_view_models::pages::PageRef {
    bcode_page::fence_page_ref(
        &bcode_page::fence::page_fences(&format!("```page id=ask\n{PAGE}\n```\n"))[0],
        &bcode_page_models::PagePolicy::default(),
    )
}

fn paint(view: &mut PageSurfaceView, area: Rect) -> Vec<String> {
    let mut buffer = Buffer::empty(area);
    {
        let mut frame = Frame::new(&mut buffer);
        let mut cx = PaintCx::new(&mut frame);
        view.render_with_host(area, &mut cx, None, &Host);
    }
    (area.y..area.bottom())
        .map(|y| {
            (area.x..area.right())
                .map(|x| {
                    buffer
                        .get(Point::new(x, y))
                        .map_or(" ", |cell| cell.symbol.as_str())
                        .to_owned()
                })
                .collect::<String>()
        })
        .collect()
}

fn find(rows: &[String], needle: &str) -> Option<Point> {
    rows.iter().enumerate().find_map(|(y, row)| {
        let byte = row.find(needle)?;
        Some(Point::new(
            u16::try_from(row[..byte].chars().count()).ok()?,
            u16::try_from(y).ok()?,
        ))
    })
}

fn view(
    page: Option<bcode_session_view_models::pages::PageRef>,
) -> (PageSurfaceView, Arc<Mutex<Vec<PluginTuiPageMessage>>>) {
    let messages = Arc::new(Mutex::new(Vec::new()));
    let stub = Stub {
        page,
        messages: Arc::clone(&messages),
    };
    (
        PageSurfaceView::new(
            Box::new(stub),
            crate::transcript_v2_host::pages::builtin_worker(),
        ),
        messages,
    )
}

#[test]
fn a_mounted_page_replaces_the_surface_rendering_and_its_messages_reach_the_surface() {
    let (mut view, messages) = view(Some(page()));
    let area = Rect::new(0, 0, 40, 6);
    assert!(view.preferred_height(40) >= 2);
    let rows = paint(&mut view, area);
    assert!(find(&rows, "native fallback").is_none(), "{rows:?}");
    let button = find(&rows, "Choose").expect("button painted");
    // The press and the release reach the page; together they click the button.
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        let result = view.handle_event_result(&Event::Mouse(MouseEvent::new(kind, button)), &Host);
        assert_ne!(result.outcome, bmux_tui::event::EventOutcome::Ignored);
    }
    let messages = messages.lock().unwrap().clone();
    assert_eq!(messages.len(), 1, "one message from the click");
    assert_eq!(messages[0].method, "send");
    assert!(messages[0].payload.contains("\"choice\""));
    let rows = paint(&mut view, area);
    assert!(
        find(&rows, "sent").is_some(),
        "the script changed the page: {rows:?}"
    );
    // `esc` still reaches the surface (it closes).
    let close = view.handle_event(
        &Event::Key(bmux_keyboard::parse_key_stroke("escape").unwrap()),
        &Host,
    );
    assert!(matches!(close, PluginTuiAction::Close { .. }));
}

#[test]
fn surfaces_without_a_page_render_themselves() {
    let (mut view, _) = view(None);
    let rows = paint(&mut view, Rect::new(0, 0, 30, 3));
    assert!(find(&rows, "native fallback").is_some());
    let mut without_html = page();
    without_html.html = None;
    let (mut view, _) = self::view(Some(without_html));
    let rows = paint(&mut view, Rect::new(0, 0, 30, 3));
    assert!(
        find(&rows, "native fallback").is_some(),
        "no renderable HTML: fallback"
    );
}
