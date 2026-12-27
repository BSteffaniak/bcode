//! Plugin-owned persisted metrics dashboard surface.

use bcode_metrics::dashboard::{
    MetricDomain, MetricDomainSummary, MetricFilter, MetricFilterOp, MetricFilterTarget,
    MetricGroupBy, MetricSort, MetricSortDirection, MetricSortField, MetricsDashboardData,
    MetricsDashboardQuery, MetricsHealth, query_dashboard_report,
};
use bcode_metrics::{MetricsEventLogConfig, MetricsRegistry, MetricsReport};
use bcode_plugin_sdk::path::display_from_current_dir;
use bcode_plugin_sdk::tui::{PluginTuiAction, PluginTuiHost, PluginTuiSurface, PluginTuiTheme};
use bmux_tui::component::{Component, Constraints, LayoutCx};
use bmux_tui::event::{Event, MouseEventKind};
#[cfg(test)]
use bmux_tui::frame::Frame;
use bmux_tui::geometry::Rect;
use bmux_tui::paint::{LocalRect, PaintCx};
use bmux_tui::prelude::{Line, Span};
use bmux_tui::style::{Color, Modifier, Style};
use bmux_tui_components::action_row::{
    ActionButton, ActionRow, ActionRowComponent, ActionRowOutcome, ActionRowState,
};
use bmux_tui_components::bar_chart::{BarChartItem, BarChartStyles};
use bmux_tui_components::button::ButtonStyles;
use bmux_tui_components::key_hint_bar::{KeyHint, KeyHintBarComponent, KeyHintBarStyles};
use bmux_tui_components::sparkline::{SparklineComponent, SparklinePolicy, SparklineStyles};
use bmux_tui_components::tab_bar::{
    TabBar, TabBarComponent, TabBarOutcome, TabBarState, TabBarStyles, TabItem,
};
use bmux_tui_components::table::{
    Table, TableColumn, TableOutcome, TableRow, TableState, TableStyles,
};
use std::path::PathBuf;

const TITLE_HEIGHT: u16 = 2;
const TAB_HEIGHT: u16 = 1;
const ACTION_HEIGHT: u16 = 1;
const STATUS_HEIGHT: u16 = 1;
const CARD_HEIGHT: u16 = 4;

thread_local! {
    static ACTIVE_THEME: std::cell::Cell<Option<PluginTuiTheme>> = const { std::cell::Cell::new(None) };
}

fn theme_color(select: impl FnOnce(PluginTuiTheme) -> Option<Color>, fallback: Color) -> Color {
    ACTIVE_THEME.with(|theme| theme.get().and_then(select).unwrap_or(fallback))
}

fn theme_style(select: impl FnOnce(PluginTuiTheme) -> Style, fallback: Style) -> Style {
    ACTIVE_THEME.with(|theme| theme.get().map_or(fallback, select))
}

fn selected_style() -> Style {
    theme_style(
        |theme| theme.selection,
        Style::new().fg(Color::Black).bg(Color::Rgb(56, 189, 248)),
    )
}

fn dashboard_bg() -> Color {
    theme_color(|theme| theme.canvas.bg, Color::Rgb(8, 13, 20))
}

fn panel() -> Color {
    dashboard_bg()
}

fn panel_alt() -> Color {
    theme_color(
        |theme| theme.selection.bg.or(theme.canvas.bg),
        Color::Rgb(20, 31, 45),
    )
}

fn border() -> Color {
    theme_color(|theme| theme.border.fg, Color::Rgb(51, 65, 85))
}

fn accent() -> Color {
    theme_color(|theme| theme.focused.fg, Color::Rgb(56, 189, 248))
}

fn success() -> Color {
    theme_color(|theme| theme.diff.added.fg, Color::Rgb(34, 197, 94))
}

fn warning() -> Color {
    theme_color(|theme| theme.diff.hunk.fg, Color::Rgb(250, 204, 21))
}

fn danger() -> Color {
    theme_color(|theme| theme.diff.removed.fg, Color::Rgb(248, 113, 113))
}

fn muted() -> Color {
    theme_color(|theme| theme.muted.fg, Color::Rgb(148, 163, 184))
}

fn text() -> Color {
    theme_color(|theme| theme.text.fg, Color::Rgb(226, 232, 240))
}

fn purple() -> Color {
    theme_color(|theme| theme.focused.fg, Color::Rgb(168, 85, 247))
}

/// Persisted metrics dashboard surface.
#[derive(Debug)]
pub struct MetricsDashboardSurface {
    shortcuts: Vec<(String, String)>,
    metrics_path: PathBuf,
    report: MetricsReport,
    dashboard: MetricsDashboardData,
    tab_state: TabBarState,
    row_state: TableState,
    facet_state: TableState,
    action_state: ActionRowState,
    status: String,
    query: MetricsDashboardQuery,
    facets: Vec<bcode_metrics::dashboard::MetricFacet>,
    total_events: usize,
    filtered_events: usize,
    tab_area: Rect,
    content_area: Rect,
    action_area: Rect,
    main_table_area: Rect,
    facet_area: Rect,
}

/// Parse generic dashboard query options, accepting legacy `session_id` as a label filter.
///
/// A `query` entry that is missing or cannot be decoded is replaced by the default query.
#[must_use]
pub fn dashboard_query_from_options(options: &serde_json::Value) -> MetricsDashboardQuery {
    let mut query = options
        .get("query")
        .cloned()
        .and_then(|value| serde_json::from_value::<MetricsDashboardQuery>(value).ok())
        .unwrap_or_default();
    if let Some(session_id) = options
        .get("session_id")
        .and_then(serde_json::Value::as_str)
    {
        query.filters.push(MetricFilter {
            target: MetricFilterTarget::Label("session_id".to_owned()),
            op: MetricFilterOp::Equals,
            value: Some(session_id.to_owned()),
        });
    }
    query
}

impl MetricsDashboardSurface {
    fn update_shortcuts(&mut self, host: &dyn PluginTuiHost) {
        self.shortcuts = crate::tui::dashboard_keymap_actions()
            .into_iter()
            .filter_map(|action| {
                let keys = host.keymap_keys(&action.scope, &action.id);
                (!keys.is_empty()).then(|| (keys.join("/"), action.description))
            })
            .collect();
    }

    /// Create a dashboard from the recent events of the log at `metrics_path`, applying `query`.
    ///
    /// A path with an extension, such as `events.jsonl`, stands for its parent directory, which
    /// holds the log segments. A log that cannot be read gives an empty dashboard.
    ///
    /// # Panics
    ///
    /// Panics if a metrics writer thread is needed for the log and cannot be started.
    #[must_use]
    pub fn load(metrics_path: PathBuf, query: MetricsDashboardQuery) -> Self {
        let (report, query_result, status) = load_report(&metrics_path, &query);
        Self {
            shortcuts: Vec::new(),
            metrics_path,
            report,
            dashboard: query_result.dashboard,
            tab_state: TabBarState::new(Some(0)),
            row_state: TableState::new(Some(0)),
            facet_state: TableState::new(Some(0)),
            action_state: ActionRowState::new(),
            status,
            query,
            facets: query_result.facets,
            total_events: query_result.total_events,
            filtered_events: query_result.filtered_events,
            tab_area: Rect::new(0, 0, 0, 0),
            content_area: Rect::new(0, 0, 0, 0),
            action_area: Rect::new(0, 0, 0, 0),
            main_table_area: Rect::new(0, 0, 0, 0),
            facet_area: Rect::new(0, 0, 0, 0),
        }
    }

    fn reload(&mut self) {
        let (report, query_result, status) = load_report(&self.metrics_path, &self.query);
        self.report = report;
        self.dashboard = query_result.dashboard;
        self.facets = query_result.facets;
        self.total_events = query_result.total_events;
        self.filtered_events = query_result.filtered_events;
        self.status = status;
        self.row_state = TableState::new(Some(0));
        self.facet_state = TableState::new(Some(0));
    }

    fn selected_domain(&self) -> MetricDomain {
        domain_from_index(self.tab_state.selected().unwrap_or(0))
    }

    fn selected_summary(&self) -> Option<&MetricDomainSummary> {
        let domain = self.selected_domain();
        self.dashboard
            .domains
            .iter()
            .find(|summary| summary.domain == domain)
    }

    fn handle_action(&mut self, action: &str) -> PluginTuiAction {
        match action {
            "refresh" => {
                self.reload();
                PluginTuiAction::Redraw
            }
            "overview" => {
                self.tab_state.set_selected(Some(0));
                PluginTuiAction::Redraw
            }
            "sort" => {
                self.cycle_sort();
                PluginTuiAction::Redraw
            }
            "group" => {
                self.cycle_group_by();
                PluginTuiAction::Redraw
            }
            "filter" => {
                self.filter_by_selected_row_label();
                PluginTuiAction::Redraw
            }
            "clear" => {
                self.query.filters.clear();
                self.reload();
                PluginTuiAction::Redraw
            }
            "close" => PluginTuiAction::Close { outcome: None },
            _ => PluginTuiAction::None,
        }
    }

    fn render_dashboard(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        render_header(area, frame, "Metrics Dashboard", &self.status);
        self.tab_area = Rect::new(
            area.x,
            area.y.saturating_add(TITLE_HEIGHT),
            area.width,
            TAB_HEIGHT,
        );
        let tabs = dashboard_tabs();
        let state = std::cell::RefCell::new(self.tab_state.clone());
        let component =
            TabBarComponent::new("metrics.tabs", &tabs, &state).styles(metric_tab_styles());
        paint_dashboard_component(&component, self.tab_area, frame);
        let body = Rect::new(
            area.x,
            area.y.saturating_add(TITLE_HEIGHT + TAB_HEIGHT),
            area.width,
            area.height.saturating_sub(TITLE_HEIGHT + TAB_HEIGHT),
        );
        let (content_area, action_area, status_area) = split_body_actions(body);
        self.content_area = content_area;
        self.action_area = action_area;
        self.render_domain(content_area, frame);
        let actions = dashboard_actions();
        let state = std::cell::Cell::new(self.action_state);
        let component = ActionRowComponent::new("metrics.actions", &actions, &state)
            .styles(metric_button_styles());
        paint_dashboard_component(&component, action_area, frame);
        render_status(status_area, frame, &self.shortcuts);
    }

    fn render_domain(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        let Some(summary) = self.selected_summary().cloned() else {
            render_panel_title(area, frame, "No metrics loaded");
            return;
        };
        render_panel_title(
            area,
            frame,
            &format!(
                "{} command center | {} / {} events | filters: {} | group: {} | sort: {}",
                domain_title(summary.domain),
                self.filtered_events,
                self.total_events,
                if self.query.filters.is_empty() {
                    "none".to_owned()
                } else {
                    self.query
                        .filters
                        .iter()
                        .map(filter_label)
                        .collect::<Vec<_>>()
                        .join(", ")
                },
                group_label(&self.query.group_by),
                sort_label(&self.query.sort)
            ),
        );
        let inner = inset_top(area, 1);
        let card_area = Rect::new(inner.x, inner.y, inner.width, CARD_HEIGHT);
        render_cards(frame, card_area, &summary.cards);
        let below_cards_y = inner.y.saturating_add(CARD_HEIGHT).saturating_add(1);
        let below_cards = Rect::new(
            inner.x,
            below_cards_y,
            inner.width,
            inner.height.saturating_sub(CARD_HEIGHT).saturating_sub(1),
        );
        let rows = split_rows(below_cards, 2, 1);
        if let Some(top) = rows.first().copied() {
            let columns = split_columns(top, 2, 2);
            if let Some(left) = columns.first().copied() {
                self.render_series(left, frame, &summary);
            }
            if let Some(right) = columns.get(1).copied() {
                self.render_facets(right, frame);
            }
        }
        if let Some(bottom) = rows.get(1).copied() {
            self.main_table_area = bottom;
            self.render_main_table(bottom, frame, &summary);
        }
    }

    fn render_series(
        &self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        summary: &MetricDomainSummary,
    ) {
        render_panel_title(area, frame, "Recent timeline");
        let area = inset_top(area, 1);
        let Some(series) = summary.series.first() else {
            return;
        };
        let spark = SparklineComponent::new("metrics.series", &series.points)
            .policy(SparklinePolicy::default())
            .styles(metric_sparkline_styles());
        paint_dashboard_component(&spark, area, frame);
    }

    fn render_facets(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        render_panel_title(area, frame, "Label facets");
        let (columns, rows) = facet_table(&self.facets);
        self.facet_area = inset_top(area, 1);
        render_metric_table(frame, self.facet_area, &columns, &rows, &self.facet_state);
    }

    fn render_main_table(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        summary: &MetricDomainSummary,
    ) {
        render_panel_title(area, frame, "Metric groups");
        let rows = summary
            .rows
            .iter()
            .map(|row| {
                table_row(vec![
                    row.metric.clone(),
                    row.group.clone(),
                    row.count.to_string(),
                    format_metric_value(&row.metric, row.average),
                    format_metric_value(&row.metric, row.max),
                ])
            })
            .collect::<Vec<_>>();
        let columns = vec![
            TableColumn::new("Metric").fixed(34),
            TableColumn::new("Labels").fixed(44),
            TableColumn::new("Count").fixed(10),
            TableColumn::new("Avg").fixed(10),
            TableColumn::new("Max").fixed(10),
        ];
        self.main_table_area = inset_top(area, 1);
        render_metric_table(
            frame,
            self.main_table_area,
            &columns,
            &rows,
            &self.row_state,
        );
    }

    fn selected_row(&self) -> Option<bcode_metrics::dashboard::MetricTableRow> {
        let selected = self.row_state.selected()?;
        self.selected_summary()?.rows.get(selected).cloned()
    }

    fn filter_by_selected_row_label(&mut self) {
        let Some(row) = self.selected_row() else {
            return;
        };
        let Some((key, value)) = row.labels.iter().next() else {
            return;
        };
        self.query.filters.push(MetricFilter {
            target: MetricFilterTarget::Label(key.clone()),
            op: MetricFilterOp::Equals,
            value: Some(value.clone()),
        });
        self.reload();
    }

    fn cycle_sort(&mut self) {
        self.query.sort.field = match &self.query.sort.field {
            MetricSortField::Max => MetricSortField::Count,
            MetricSortField::Count => MetricSortField::Average,
            MetricSortField::Average => MetricSortField::LastSeen,
            MetricSortField::LastSeen => MetricSortField::Metric,
            MetricSortField::Metric => MetricSortField::Group,
            MetricSortField::Group | MetricSortField::Label(_) => MetricSortField::Max,
        };
        self.reload();
    }

    fn toggle_sort_direction(&mut self) {
        self.query.sort.direction = match self.query.sort.direction {
            MetricSortDirection::Asc => MetricSortDirection::Desc,
            MetricSortDirection::Desc => MetricSortDirection::Asc,
        };
        self.reload();
    }

    fn cycle_group_by(&mut self) {
        self.query.group_by = match &self.query.group_by {
            MetricGroupBy::MetricAndLabels => MetricGroupBy::Metric,
            MetricGroupBy::Metric => self.facets.first().map_or(MetricGroupBy::Domain, |facet| {
                MetricGroupBy::Label(facet.key.clone())
            }),
            MetricGroupBy::Label(_) => MetricGroupBy::Domain,
            MetricGroupBy::Domain | MetricGroupBy::Labels(_) => MetricGroupBy::MetricAndLabels,
        };
        self.reload();
    }

    fn handle_tables(&mut self, event: &Event) -> bool {
        let Some(summary) = self.selected_summary().cloned() else {
            return false;
        };
        let main_rows = summary
            .rows
            .iter()
            .map(|row| table_row(vec![row.metric.clone(), row.group.clone()]))
            .collect::<Vec<_>>();
        let main_columns = vec![
            TableColumn::new("Metric").fixed(34),
            TableColumn::new("Labels").fixed(44),
        ];
        if handle_metric_table_event(
            self.main_table_area,
            &main_columns,
            &main_rows,
            &mut self.row_state,
            event,
        ) {
            return true;
        }
        let (facet_columns, facet_rows) = facet_table(&self.facets);
        handle_metric_table_event(
            self.facet_area,
            &facet_columns,
            &facet_rows,
            &mut self.facet_state,
            event,
        )
    }

    /// Route only semantic native events through the original component priority;
    /// unresolved physical keyboard input never reaches here.
    fn handle_control_event(&mut self, event: &Event) -> PluginTuiAction {
        match TabBar::new(&dashboard_tabs())
            .styles(metric_tab_styles())
            .handle_event(self.tab_area, &mut self.tab_state, event)
        {
            TabBarOutcome::Selected(_) | TabBarOutcome::Redraw => return PluginTuiAction::Redraw,
            // These tab bars have no close buttons.
            TabBarOutcome::Ignored | TabBarOutcome::Close(_) => {}
        }
        if self.handle_tables(event) {
            return PluginTuiAction::Redraw;
        }
        match themed_action_row(&dashboard_actions()).handle_event(
            self.action_area,
            &mut self.action_state,
            event,
        ) {
            ActionRowOutcome::Activated { id, .. } => self.handle_action(&id),
            outcome if outcome.needs_redraw() => PluginTuiAction::Redraw,
            _ => PluginTuiAction::None,
        }
    }

    fn handle_key_event(
        &mut self,
        event: &Event,
        host: &dyn PluginTuiHost,
    ) -> Option<PluginTuiAction> {
        let Event::Key(stroke) = event else {
            return None;
        };
        let action = host.keymap_action("metrics-dashboard", *stroke)?;
        let control = match action.as_str() {
            "bcode.metrics.previous_tab" => {
                Some(bcode_plugin_sdk::tui::keymap::controls::ControlAction::Left)
            }
            "bcode.metrics.next_tab" => {
                Some(bcode_plugin_sdk::tui::keymap::controls::ControlAction::Right)
            }
            "bcode.metrics.previous_row" => {
                Some(bcode_plugin_sdk::tui::keymap::controls::ControlAction::Up)
            }
            "bcode.metrics.next_row" => {
                Some(bcode_plugin_sdk::tui::keymap::controls::ControlAction::Down)
            }
            "bcode.metrics.first_row" => {
                Some(bcode_plugin_sdk::tui::keymap::controls::ControlAction::Home)
            }
            "bcode.metrics.last_row" => {
                Some(bcode_plugin_sdk::tui::keymap::controls::ControlAction::End)
            }
            _ => None,
        };
        let native = control.map(|action| action.native_stroke()).or_else(|| {
            bcode_plugin_sdk::tui::keymap::controls::ControlInput::from_host(
                host,
                "metrics-dashboard",
                *stroke,
                &[
                    bcode_plugin_sdk::tui::keymap::controls::ControlAction::PageUp,
                    bcode_plugin_sdk::tui::keymap::controls::ControlAction::PageDown,
                    bcode_plugin_sdk::tui::keymap::controls::ControlAction::FocusNext,
                    bcode_plugin_sdk::tui::keymap::controls::ControlAction::FocusPrevious,
                    bcode_plugin_sdk::tui::keymap::controls::ControlAction::Submit,
                    bcode_plugin_sdk::tui::keymap::controls::ControlAction::Toggle,
                ],
                false,
            )
            .native_stroke()
        });
        if let Some(stroke) = native {
            return Some(self.handle_control_event(&Event::Key(stroke)));
        }
        match action.as_str() {
            "bcode.metrics.close" => Some(PluginTuiAction::Close { outcome: None }),
            "bcode.metrics.refresh" => {
                self.reload();
                Some(PluginTuiAction::Redraw)
            }
            "bcode.metrics.sort" => {
                self.cycle_sort();
                Some(PluginTuiAction::Redraw)
            }
            "bcode.metrics.sort_direction" => {
                self.toggle_sort_direction();
                Some(PluginTuiAction::Redraw)
            }
            "bcode.metrics.group" => {
                self.cycle_group_by();
                Some(PluginTuiAction::Redraw)
            }
            "bcode.metrics.filter" => {
                self.filter_by_selected_row_label();
                Some(PluginTuiAction::Redraw)
            }
            "bcode.metrics.clear_filters" => {
                self.query.filters.clear();
                self.reload();
                Some(PluginTuiAction::Redraw)
            }
            "bcode.metrics.tab.1" => {
                self.tab_state.set_selected(Some(0));
                Some(PluginTuiAction::Redraw)
            }
            "bcode.metrics.tab.2" => {
                self.tab_state.set_selected(Some(1));
                Some(PluginTuiAction::Redraw)
            }
            "bcode.metrics.tab.3" => {
                self.tab_state.set_selected(Some(2));
                Some(PluginTuiAction::Redraw)
            }
            "bcode.metrics.tab.4" => {
                self.tab_state.set_selected(Some(3));
                Some(PluginTuiAction::Redraw)
            }
            "bcode.metrics.tab.5" => {
                self.tab_state.set_selected(Some(4));
                Some(PluginTuiAction::Redraw)
            }
            "bcode.metrics.tab.6" => {
                self.tab_state.set_selected(Some(5));
                Some(PluginTuiAction::Redraw)
            }
            "bcode.metrics.tab.7" => {
                self.tab_state.set_selected(Some(6));
                Some(PluginTuiAction::Redraw)
            }
            "bcode.metrics.tab.8" => {
                self.tab_state.set_selected(Some(7));
                Some(PluginTuiAction::Redraw)
            }
            _ => None,
        }
    }
}

impl PluginTuiSurface for MetricsDashboardSurface {
    fn poll(&mut self, host: &dyn PluginTuiHost) -> PluginTuiAction {
        let previous = self.shortcuts.clone();
        self.update_shortcuts(host);
        if self.shortcuts == previous {
            PluginTuiAction::None
        } else {
            PluginTuiAction::Redraw
        }
    }

    fn id(&self) -> &'static str {
        "bcode.metrics-dashboard"
    }

    fn title(&self) -> &'static str {
        "Metrics Dashboard"
    }

    fn render(&mut self, area: Rect, frame: &mut PaintCx<'_, '_>) {
        ACTIVE_THEME.with(|active| active.set(None));
        self.render_dashboard(area, frame);
    }

    fn render_with_theme(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&PluginTuiTheme>,
    ) {
        ACTIVE_THEME.with(|active| active.set(theme.copied()));
        if let Some(theme) = theme {
            frame.fill(LocalRect::terminal(area), " ", theme.canvas);
        }
        self.render_dashboard(area, frame);
        ACTIVE_THEME.with(|active| active.set(None));
    }

    fn prepare_keymap(&mut self, host: &dyn PluginTuiHost) {
        self.update_shortcuts(host);
    }

    fn render_with_host(
        &mut self,
        area: Rect,
        frame: &mut PaintCx<'_, '_>,
        theme: Option<&PluginTuiTheme>,
        host: &dyn PluginTuiHost,
    ) {
        self.update_shortcuts(host);
        self.render_with_theme(area, frame, theme);
    }

    fn handle_event(&mut self, event: &Event, host: &dyn PluginTuiHost) -> PluginTuiAction {
        self.update_shortcuts(host);
        if let Some(action) = self.handle_key_event(event, host) {
            return action;
        }
        // Keyboard actions are resolved above; generic controls receive pointer events only.
        if matches!(event, Event::Key(_)) {
            return PluginTuiAction::None;
        }
        match TabBar::new(&dashboard_tabs())
            .styles(metric_tab_styles())
            .handle_event(self.tab_area, &mut self.tab_state, event)
        {
            TabBarOutcome::Selected(_) | TabBarOutcome::Redraw => return PluginTuiAction::Redraw,
            // These tab bars have no close buttons.
            TabBarOutcome::Ignored | TabBarOutcome::Close(_) => {}
        }
        if self.handle_tables(event) {
            return PluginTuiAction::Redraw;
        }
        match themed_action_row(&dashboard_actions()).handle_event(
            self.action_area,
            &mut self.action_state,
            event,
        ) {
            ActionRowOutcome::Activated { id, .. } => return self.handle_action(&id),
            outcome if outcome.needs_redraw() => return PluginTuiAction::Redraw,
            _ => {}
        }
        if let Some(action) = self.handle_mouse_scroll(event) {
            return action;
        }
        PluginTuiAction::None
    }
}

impl MetricsDashboardSurface {
    fn handle_mouse_scroll(&mut self, event: &Event) -> Option<PluginTuiAction> {
        let Event::Mouse(mouse) = event else {
            return None;
        };
        match mouse.kind {
            MouseEventKind::ScrollDown => {
                let next = self.row_state.selected().unwrap_or(0).saturating_add(1);
                self.row_state.set_selected(Some(next));
                Some(PluginTuiAction::Redraw)
            }
            MouseEventKind::ScrollUp => {
                let previous = self.row_state.selected().unwrap_or(0).saturating_sub(1);
                self.row_state.set_selected(Some(previous));
                Some(PluginTuiAction::Redraw)
            }
            _ => None,
        }
    }
}

fn load_report(
    path: &PathBuf,
    query: &MetricsDashboardQuery,
) -> (
    MetricsReport,
    bcode_metrics::dashboard::MetricsDashboardQueryResult,
    String,
) {
    let report =
        MetricsRegistry::report_from_event_log_path(path, MetricsEventLogConfig::default(), 20_000);
    let query_result = query_dashboard_report(&report, query);
    let status = format!(
        "{} / {} events  {} metrics  filters={} group={} sort={}  source={}",
        query_result.filtered_events,
        query_result.total_events,
        query_result.report.descriptors.len(),
        query.filters.len(),
        group_label(&query.group_by),
        sort_label(&query.sort),
        display_from_current_dir(path)
    );
    (report, query_result, status)
}

fn sort_label(sort: &MetricSort) -> String {
    let field = match &sort.field {
        MetricSortField::Metric => "metric".to_owned(),
        MetricSortField::Group => "group".to_owned(),
        MetricSortField::Count => "count".to_owned(),
        MetricSortField::Average => "avg".to_owned(),
        MetricSortField::Max => "max".to_owned(),
        MetricSortField::LastSeen => "last_seen".to_owned(),
        MetricSortField::Label(key) => format!("label.{key}"),
    };
    let direction = match sort.direction {
        MetricSortDirection::Asc => "asc",
        MetricSortDirection::Desc => "desc",
    };
    format!("{field}:{direction}")
}

fn group_label(group_by: &MetricGroupBy) -> String {
    match group_by {
        MetricGroupBy::Metric => "metric".to_owned(),
        MetricGroupBy::MetricAndLabels => "metric+labels".to_owned(),
        MetricGroupBy::Label(key) => format!("label.{key}"),
        MetricGroupBy::Labels(keys) => format!("labels.{}", keys.join(",")),
        MetricGroupBy::Domain => "domain".to_owned(),
    }
}

fn filter_label(filter: &MetricFilter) -> String {
    let target = match &filter.target {
        MetricFilterTarget::Metric => "metric".to_owned(),
        MetricFilterTarget::Kind => "kind".to_owned(),
        MetricFilterTarget::Domain => "domain".to_owned(),
        MetricFilterTarget::Value => "value".to_owned(),
        MetricFilterTarget::Label(key) => key.clone(),
    };
    let op = match filter.op {
        MetricFilterOp::Equals => "=",
        MetricFilterOp::NotEquals => "!=",
        MetricFilterOp::Contains => "~",
        MetricFilterOp::Exists => " exists",
        MetricFilterOp::Missing => " missing",
        MetricFilterOp::GreaterThan => ">",
        MetricFilterOp::LessThan => "<",
    };
    filter.value.as_ref().map_or_else(
        || format!("{target}{op}"),
        |value| format!("{target}{op}{value}"),
    )
}
fn dashboard_tabs() -> Vec<TabItem<'static>> {
    vec![
        TabItem::new("overview", "Overview"),
        TabItem::new("providers", "Providers"),
        TabItem::new("tools", "Tools"),
        TabItem::new("plugins", "Plugins"),
        TabItem::new("sessions", "Sessions"),
        TabItem::new("ipc", "IPC"),
        TabItem::new("tui", "TUI"),
        TabItem::new("storage", "Storage"),
        TabItem::new("raw", "Raw"),
    ]
}

const fn domain_from_index(index: usize) -> MetricDomain {
    match index {
        0 => MetricDomain::Overview,
        1 => MetricDomain::Provider,
        2 => MetricDomain::Tool,
        3 => MetricDomain::Plugin,
        4 => MetricDomain::Session,
        5 => MetricDomain::Ipc,
        6 => MetricDomain::Tui,
        7 => MetricDomain::Storage,
        _ => MetricDomain::Raw,
    }
}

const fn domain_title(domain: MetricDomain) -> &'static str {
    match domain {
        MetricDomain::Overview => "Overview",
        MetricDomain::Provider => "Model Providers",
        MetricDomain::Tool => "Tools",
        MetricDomain::Plugin => "Plugins",
        MetricDomain::Session => "Sessions",
        MetricDomain::Ipc => "IPC",
        MetricDomain::Tui => "TUI",
        MetricDomain::Storage => "Metrics Storage",
        MetricDomain::Runtime => "Runtime",
        MetricDomain::Raw => "Raw Metrics",
    }
}

fn dashboard_actions() -> Vec<ActionButton> {
    vec![
        ActionButton::new("refresh", "Refresh"),
        ActionButton::new("sort", "Sort"),
        ActionButton::new("group", "Group"),
        ActionButton::new("filter", "Filter Row"),
        ActionButton::new("clear", "Clear Filters"),
        ActionButton::new("overview", "Overview"),
        ActionButton::new("close", "Close"),
    ]
}

fn themed_action_row<'a>(actions: &'a [ActionButton]) -> ActionRow<'a> {
    ActionRow::new(actions).styles(metric_button_styles())
}

fn render_cards(
    frame: &mut PaintCx<'_, '_>,
    area: Rect,
    cards: &[bcode_metrics::dashboard::MetricCard],
) {
    let rects = split_columns(area, 4, 1);
    for (index, card) in cards.iter().take(4).enumerate() {
        if let Some(rect) = rects.get(index).copied() {
            render_kpi_card(
                frame,
                rect,
                &card.title,
                &card.value,
                &card.detail,
                health_color(card.health),
            );
        }
    }
}

fn render_kpi_card(
    frame: &mut PaintCx<'_, '_>,
    area: Rect,
    label: &str,
    value: &str,
    detail: &str,
    color: Color,
) {
    if area.height == 0 {
        return;
    }
    fill_rect(frame, area, panel_alt());
    frame.write_line_with_fallback_style(
        LocalRect::terminal(Rect::new(
            area.x.saturating_add(1),
            area.y,
            area.width.saturating_sub(2),
            1,
        )),
        &Line::from_spans(vec![Span::styled(
            label,
            Style::new()
                .fg(muted())
                .bg(panel_alt())
                .add_modifier(Modifier::BOLD),
        )]),
        Style::new().bg(panel_alt()),
    );
    if area.height > 1 {
        frame.write_line_with_fallback_style(
            LocalRect::terminal(Rect::new(
                area.x.saturating_add(1),
                area.y.saturating_add(1),
                area.width.saturating_sub(2),
                1,
            )),
            &Line::from_spans(vec![Span::styled(
                value,
                Style::new()
                    .fg(color)
                    .bg(panel_alt())
                    .add_modifier(Modifier::BOLD),
            )]),
            Style::new().bg(panel_alt()),
        );
    }
    if area.height > 2 {
        frame.write_line_with_fallback_style(
            LocalRect::terminal(Rect::new(
                area.x.saturating_add(1),
                area.y.saturating_add(2),
                area.width.saturating_sub(2),
                1,
            )),
            &Line::from_spans(vec![Span::styled(
                detail,
                Style::new().fg(text()).bg(panel_alt()),
            )]),
            Style::new().bg(panel_alt()),
        );
    }
}

fn render_header(area: Rect, frame: &mut PaintCx<'_, '_>, title: &str, status: &str) {
    fill_rect(frame, area, dashboard_bg());
    let title_line = Line::from_spans(vec![
        Span::styled("  ", Style::new().bg(dashboard_bg())),
        Span::styled(
            title,
            Style::new()
                .fg(accent())
                .bg(dashboard_bg())
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("  ", Style::new().bg(dashboard_bg())),
        Span::styled(status, Style::new().fg(muted()).bg(dashboard_bg())),
    ]);
    frame.write_line_with_fallback_style(
        LocalRect::terminal(Rect::new(area.x, area.y, area.width, 1)),
        &title_line,
        Style::new().bg(dashboard_bg()),
    );
    if area.height > 1 {
        frame.write_line_with_fallback_style(
            LocalRect::terminal(Rect::new(area.x, area.y.saturating_add(1), area.width, 1)),
            &Line::from_spans(vec![Span::styled(
                "─".repeat(usize::from(area.width)),
                Style::new().fg(border()).bg(dashboard_bg()),
            )]),
            Style::new().bg(dashboard_bg()),
        );
    }
}

fn render_status(area: Rect, frame: &mut PaintCx<'_, '_>, shortcuts: &[(String, String)]) {
    let hints = shortcuts
        .iter()
        .map(|(keys, description)| KeyHint::new(keys.as_str(), description.as_str()))
        .collect::<Vec<_>>();
    let hints = KeyHintBarComponent::new("metrics.hints", &hints).styles(metric_hint_styles());
    paint_dashboard_component(&hints, area, frame);
}

fn render_panel_title(area: Rect, frame: &mut PaintCx<'_, '_>, title: &str) {
    if area.height == 0 {
        return;
    }
    frame.write_line_with_fallback_style(
        LocalRect::terminal(Rect::new(area.x, area.y, area.width, 1)),
        &Line::from_spans(vec![
            Span::styled(
                " ▸ ",
                Style::new()
                    .fg(accent())
                    .bg(panel())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                title,
                Style::new()
                    .fg(text())
                    .bg(panel())
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Style::new().bg(panel()),
    );
}

fn table_row(cells: Vec<String>) -> TableRow {
    TableRow::rich(cells.into_iter().map(Line::from).collect::<Vec<_>>())
}

/// The columns and rows of the label facets, as painted and as hit by the mouse.
fn facet_table(
    facets: &[bcode_metrics::dashboard::MetricFacet],
) -> ([TableColumn<'static>; 3], Vec<TableRow>) {
    let rows = facets
        .iter()
        .flat_map(|facet| {
            facet.values.iter().take(3).map(|value| {
                table_row(vec![
                    facet.key.clone(),
                    value.value.clone(),
                    value.count.to_string(),
                ])
            })
        })
        .take(12)
        .collect();
    let columns = [
        TableColumn::new("Label").fixed(20),
        TableColumn::new("Value").fixed(38),
        TableColumn::new("Count").fixed(8),
    ];
    (columns, rows)
}

fn metric_table<'a>(columns: &'a [TableColumn<'a>], rows: &'a [TableRow]) -> Table<'a> {
    Table::new(columns, rows).styles(metric_table_styles())
}

fn render_metric_table(
    frame: &mut PaintCx<'_, '_>,
    area: Rect,
    columns: &[TableColumn<'_>],
    rows: &[TableRow],
    state: &TableState,
) {
    metric_table(columns, rows).paint(area, state, frame);
}

fn handle_metric_table_event(
    area: Rect,
    columns: &[TableColumn<'_>],
    rows: &[TableRow],
    state: &mut TableState,
    event: &Event,
) -> bool {
    table_action(metric_table(columns, rows).handle_event(area, state, event))
}

fn table_action(outcome: TableOutcome) -> bool {
    !matches!(outcome, TableOutcome::Ignored)
}

fn split_body_actions(area: Rect) -> (Rect, Rect, Rect) {
    let status_y = area.bottom().saturating_sub(STATUS_HEIGHT);
    let action_y = status_y.saturating_sub(ACTION_HEIGHT);
    (
        Rect::new(area.x, area.y, area.width, action_y.saturating_sub(area.y)),
        Rect::new(area.x, action_y, area.width, ACTION_HEIGHT),
        Rect::new(area.x, status_y, area.width, STATUS_HEIGHT),
    )
}

fn split_columns(area: Rect, columns: u16, gap: u16) -> Vec<Rect> {
    if columns == 0 {
        return Vec::new();
    }
    let total_gap = gap.saturating_mul(columns.saturating_sub(1));
    let width = area.width.saturating_sub(total_gap) / columns;
    (0..columns)
        .map(|index| {
            let x = area
                .x
                .saturating_add(index.saturating_mul(width.saturating_add(gap)));
            Rect::new(
                x,
                area.y,
                if index + 1 == columns {
                    area.right().saturating_sub(x)
                } else {
                    width
                },
                area.height,
            )
        })
        .collect()
}

fn split_rows(area: Rect, rows: u16, gap: u16) -> Vec<Rect> {
    if rows == 0 {
        return Vec::new();
    }
    let total_gap = gap.saturating_mul(rows.saturating_sub(1));
    let height = area.height.saturating_sub(total_gap) / rows;
    (0..rows)
        .map(|index| {
            let y = area
                .y
                .saturating_add(index.saturating_mul(height.saturating_add(gap)));
            Rect::new(
                area.x,
                y,
                area.width,
                if index + 1 == rows {
                    area.bottom().saturating_sub(y)
                } else {
                    height
                },
            )
        })
        .collect()
}

fn inset_top(area: Rect, top: u16) -> Rect {
    Rect::new(
        area.x,
        area.y.saturating_add(top),
        area.width,
        area.height.saturating_sub(top),
    )
}

fn fill_rect(frame: &mut PaintCx<'_, '_>, area: Rect, color: Color) {
    for y in area.y..area.bottom() {
        frame.write_line_with_fallback_style(
            LocalRect::terminal(Rect::new(area.x, y, area.width, 1)),
            &Line::from_spans(vec![Span::styled(
                " ".repeat(usize::from(area.width)),
                Style::new().bg(color),
            )]),
            Style::new().bg(color),
        );
    }
}

fn metric_table_styles() -> TableStyles {
    TableStyles {
        scrollbar: bmux_tui_components::scrollbar::ScrollbarStyles::default(),
        header: Style::new()
            .fg(accent())
            .bg(panel())
            .add_modifier(Modifier::BOLD),
        row: Style::new().fg(text()).bg(panel()),
        selected: selected_style().add_modifier(Modifier::BOLD),
        selected_column: selected_style(),
        selected_cell: theme_style(
            |theme| {
                theme
                    .component_theme()
                    .map_or(theme.selection, |theme| theme.warning)
            },
            Style::new().fg(Color::Black).bg(warning()),
        )
        .add_modifier(Modifier::BOLD),
        hovered: theme_style(
            |theme| theme.focused,
            Style::new().fg(Color::White).bg(panel_alt()),
        ),
        disabled: Style::new().fg(muted()).bg(panel()),
        separator: Style::new().fg(border()).bg(panel()),
        empty: Style::new().fg(muted()).bg(panel()),
    }
}

fn metric_tab_styles() -> TabBarStyles {
    TabBarStyles {
        normal: Style::new().fg(muted()).bg(dashboard_bg()),
        selected: selected_style().add_modifier(Modifier::BOLD),
        focused: Style::new()
            .fg(text())
            .bg(panel_alt())
            .add_modifier(Modifier::UNDERLINE),
        hovered: Style::new().fg(text()).bg(panel_alt()),
        pressed: selected_style().add_modifier(Modifier::BOLD),
        disabled: Style::new().fg(border()).bg(dashboard_bg()),
        separator: Style::new().fg(border()).bg(dashboard_bg()),
    }
}

fn metric_hint_styles() -> KeyHintBarStyles {
    KeyHintBarStyles {
        key: Style::new()
            .fg(accent())
            .bg(dashboard_bg())
            .add_modifier(Modifier::BOLD),
        label: Style::new().fg(text()).bg(dashboard_bg()),
        separator: Style::new().fg(border()).bg(dashboard_bg()),
        disabled: Style::new().fg(muted()).bg(dashboard_bg()),
        background: Style::new().bg(dashboard_bg()),
    }
}

fn metric_button_styles() -> ButtonStyles {
    ButtonStyles {
        normal: Style::new().fg(text()).bg(panel_alt()),
        hovered: theme_style(
            |theme| theme.focused,
            Style::new().fg(Color::Black).bg(accent()),
        ),
        pressed: selected_style().add_modifier(Modifier::BOLD),
        focused: Style::new()
            .fg(text())
            .bg(panel_alt())
            .add_modifier(Modifier::UNDERLINE),
        disabled: Style::new().fg(muted()).bg(dashboard_bg()),
    }
}

fn metric_sparkline_styles() -> SparklineStyles {
    SparklineStyles {
        normal: Style::new().fg(accent()).bg(panel_alt()),
        latest: Style::new()
            .fg(warning())
            .bg(panel_alt())
            .add_modifier(Modifier::BOLD),
        first: Style::new().fg(purple()).bg(panel_alt()),
        high: Style::new()
            .fg(success())
            .bg(panel_alt())
            .add_modifier(Modifier::BOLD),
        low: Style::new().fg(danger()).bg(panel_alt()),
        empty: Style::new().fg(muted()).bg(panel_alt()),
        background: Style::new().bg(panel_alt()),
    }
}

#[allow(dead_code)]
fn metric_bar_chart_styles() -> BarChartStyles {
    BarChartStyles {
        label: Style::new().fg(text()).bg(panel()),
        bar: Style::new()
            .fg(accent())
            .bg(panel())
            .add_modifier(Modifier::BOLD),
        empty: Style::new().fg(border()).bg(panel()),
        value: Style::new().fg(muted()).bg(panel()),
        empty_message: Style::new().fg(muted()).bg(panel()),
    }
}

#[allow(dead_code)]
fn bar_items(rows: &[bcode_metrics::dashboard::MetricTableRow]) -> Vec<BarChartItem<'_>> {
    rows.iter()
        .take(8)
        .map(|row| BarChartItem::new(row.metric.as_str(), row.max))
        .collect()
}

fn health_color(health: MetricsHealth) -> Color {
    match health {
        MetricsHealth::Good => success(),
        MetricsHealth::Warning => warning(),
        MetricsHealth::Critical => danger(),
    }
}

fn format_metric_value(metric: &str, value: u64) -> String {
    if metric.ends_with("duration_ms") {
        format_duration(value)
    } else if metric.ends_with("bytes")
        || metric.ends_with("payload_bytes")
        || metric.ends_with("output_bytes")
    {
        format_bytes(value)
    } else {
        format_count(value)
    }
}

fn format_duration(value: u64) -> String {
    if value >= 1_000 {
        format!("{}.{}s", value / 1_000, (value % 1_000) / 100)
    } else {
        format!("{value}ms")
    }
}

fn format_bytes(value: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    if value >= MIB {
        format!("{}.{}MiB", value / MIB, (value % MIB) / (MIB / 10))
    } else if value >= KIB {
        format!("{}.{}KiB", value / KIB, (value % KIB) / (KIB / 10))
    } else {
        format!("{value}B")
    }
}

fn format_count(value: u64) -> String {
    if value >= 1_000_000 {
        format!("{}.{}m", value / 1_000_000, (value % 1_000_000) / 100_000)
    } else if value >= 1_000 {
        format!("{}.{}k", value / 1_000, (value % 1_000) / 100)
    } else {
        value.to_string()
    }
}

fn paint_dashboard_component(component: &impl Component, area: Rect, cx: &mut PaintCx<'_, '_>) {
    let layout = component.layout(Constraints::tight(area.size()), &mut LayoutCx::new());
    cx.with_child(
        i32::from(area.x),
        i64::from(area.y),
        LocalRect::new(0, 0, area.width, area.height),
        |cx| component.paint(&layout, cx),
    );
}

#[cfg(test)]
mod tests {
    use bcode_plugin_sdk::tui::{
        PLUGIN_TUI_COMPONENT_THEME_VERSION, PluginTuiDiffTheme, PluginTuiSourceTheme,
        PluginTuiSyntaxColor, PluginTuiSyntaxTheme, PluginTuiTheme,
    };
    use bmux_tui::buffer::Buffer;

    use super::*;

    #[test]
    fn remapped_close_dispatch_and_hints_use_the_same_registry() {
        struct Host(bcode_plugin_sdk::tui::keymap::KeymapRegistry);
        impl PluginTuiHost for Host {
            fn spawn(&self, _task: bcode_plugin_sdk::tui::PluginTask) {}
            fn spawn_blocking(&self, _task: Box<dyn FnOnce() + Send + 'static>) {}
            fn request_redraw(&self) {}
            fn keymap_action(
                &self,
                scope: &str,
                stroke: bmux_keyboard::KeyStroke,
            ) -> Option<String> {
                self.0.action_for_key(scope, stroke).map(str::to_owned)
            }
            fn keymap_is_overridden(&self, scope: &str, stroke: bmux_keyboard::KeyStroke) -> bool {
                self.0.is_overridden_key(scope, stroke)
            }
            fn keymap_keys(&self, scope: &str, action: &str) -> Vec<String> {
                self.0
                    .keys_for_action(scope, action)
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            }
        }
        let mut registry = bcode_plugin_sdk::tui::keymap::KeymapRegistry::default();
        for action in crate::tui::dashboard_keymap_actions() {
            registry.register(action).unwrap();
        }
        registry
            .configure(std::collections::BTreeMap::from([(
                "metrics-dashboard".into(),
                std::collections::BTreeMap::from([
                    ("ctrl+x".into(), "bcode.metrics.close".into()),
                    ("ctrl+n".into(), "bcode.metrics.next_tab".into()),
                    ("space".into(), String::new()),
                ]),
            )]))
            .unwrap();
        let host = Host(registry);
        let mut surface =
            MetricsDashboardSurface::load(PathBuf::new(), MetricsDashboardQuery::default());
        surface.update_shortcuts(&host);
        let selected = surface.tab_state.selected();
        let old_arrow = Event::Key(bmux_keyboard::parse_key_stroke("right").unwrap());
        assert!(matches!(
            surface.handle_event(&old_arrow, &host),
            PluginTuiAction::None
        ));
        assert_eq!(surface.tab_state.selected(), selected);
        let next_tab = Event::Key(bmux_keyboard::parse_key_stroke("ctrl+n").unwrap());
        surface.handle_event(&next_tab, &host);
        assert_eq!(surface.tab_state.selected(), Some(1));
        let disabled = Event::Key(bmux_keyboard::parse_key_stroke("space").unwrap());
        assert!(matches!(
            surface.handle_event(&disabled, &host),
            PluginTuiAction::None
        ));
        assert!(
            surface
                .shortcuts
                .contains(&("ctrl+x".into(), "Close dashboard".into()))
        );
        let old_key = Event::Key(bmux_keyboard::parse_key_stroke("q").unwrap());
        assert!(surface.handle_key_event(&old_key, &host).is_none());
        let new_key = Event::Key(bmux_keyboard::parse_key_stroke("ctrl+x").unwrap());
        assert!(matches!(
            surface.handle_key_event(&new_key, &host),
            Some(PluginTuiAction::Close { .. })
        ));
    }

    fn plugin_theme() -> PluginTuiTheme {
        let style = Style::new();
        let syntax = PluginTuiSyntaxColor::from_tui(Color::Default);
        PluginTuiTheme {
            component_theme_version: PLUGIN_TUI_COMPONENT_THEME_VERSION,
            terminal: None,
            canvas: style.bg(Color::Blue),
            text: style.fg(Color::White),
            muted: style.fg(Color::Yellow),
            border: style.fg(Color::Cyan),
            focused: style.fg(Color::Magenta),
            selection: style.fg(Color::Black).bg(Color::Green),
            source: PluginTuiSourceTheme {
                source: style,
                border: style,
                gutter: style,
                truncated: style,
            },
            diff: PluginTuiDiffTheme {
                text: style,
                muted: style,
                title: style,
                label: style,
                added: style.fg(Color::Green),
                removed: style.fg(Color::Red),
                hunk: style.fg(Color::Yellow),
                added_row: style,
                removed_row: style,
                added_emphasis: style,
                removed_emphasis: style,
            },
            syntax: PluginTuiSyntaxTheme {
                text: syntax,
                comment: syntax,
                keyword: syntax,
                function: syntax,
                variable: syntax,
                string: syntax,
                number: syntax,
                type_name: syntax,
                operator: syntax,
                punctuation: syntax,
                heading: syntax,
                link: syntax,
                raw: syntax,
                constant: None,
                parameter: None,
                property: None,
                builtin: None,
                tag: None,
                attribute: None,
            },
            component: bcode_plugin_sdk::tui::ComponentTheme::terminal_default(),
        }
        .with_legacy_component()
    }

    #[test]
    fn dashboard_uses_host_theme_and_bounds_interaction_areas() {
        let mut surface = MetricsDashboardSurface::load(
            PathBuf::from("/definitely/missing/bcode-metrics.jsonl"),
            MetricsDashboardQuery::default(),
        );
        let area = Rect::new(0, 0, 36, 14);
        let mut buffer = Buffer::empty(area);
        let theme = plugin_theme();
        surface.render_with_theme(
            area,
            &mut PaintCx::new(&mut Frame::new(&mut buffer)),
            Some(&theme),
        );

        assert!(
            buffer
                .cells()
                .iter()
                .any(|cell| cell.style.bg == theme.canvas.bg)
        );
        for interaction_area in [
            surface.tab_area,
            surface.content_area,
            surface.action_area,
            surface.main_table_area,
            surface.facet_area,
        ] {
            assert!(interaction_area.right() <= area.right());
            assert!(interaction_area.bottom() <= area.bottom());
        }
    }

    #[test]
    fn a_click_on_a_label_facet_selects_that_facet() {
        let log = tempfile::tempdir().expect("log directory");
        let metrics = MetricsRegistry::with_event_log(log.path().join("events.jsonl"));
        for tool in ["shell", "read", "search"] {
            let labels = [("tool".to_owned(), tool.to_owned())].into();
            metrics.record_histogram_with_labels("tool.exec.duration_ms", 20, labels);
        }
        let _ = metrics.flush_persistence();
        let mut surface = MetricsDashboardSurface::load(
            log.path().join("events.jsonl"),
            MetricsDashboardQuery::default(),
        );
        let area = Rect::new(0, 0, 160, 40);
        let mut buffer = Buffer::empty(area);
        surface.render(area, &mut PaintCx::new(&mut Frame::new(&mut buffer)));

        // The row of the third facet, below the header of its table.
        let facets = surface.facet_area;
        let row = (facets.y..facets.bottom())
            .find(|row| {
                (facets.x..facets.right())
                    .filter_map(|x| buffer.get(bmux_tui::geometry::Point::new(x, *row)))
                    .map(|cell| cell.symbol.as_str())
                    .collect::<String>()
                    .contains("shell")
            })
            .expect("the facet is painted");
        let expected = surface.facets[0]
            .values
            .iter()
            .position(|value| value.value == "shell");
        let click = |kind| {
            Event::Mouse(bmux_tui::event::MouseEvent {
                kind,
                position: bmux_tui::geometry::Point::new(facets.x + 2, row),
                modifiers: bmux_tui::event::MouseModifiers::default(),
            })
        };
        let button = bmux_tui::event::MouseButton::Left;
        let changed = surface.handle_tables(&click(MouseEventKind::Down(button)));
        assert!(surface.handle_tables(&click(MouseEventKind::Up(button))) || changed);
        assert_eq!(surface.facet_state.selected(), expected);
        assert_eq!(surface.row_state.selected(), Some(0));
    }

    #[test]
    fn status_uses_bounded_shared_key_hints() {
        let area = Rect::new(0, 0, 24, 1);
        let mut buffer = Buffer::empty(area);
        render_status(
            area,
            &mut PaintCx::new(&mut Frame::new(&mut buffer)),
            &[("custom".into(), "close".into())],
        );

        let text = buffer.row_symbols(0).expect("status row");
        assert!(text.starts_with("custom close"));
        assert_eq!(text.chars().count(), usize::from(area.width));
    }
}
