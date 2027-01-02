//! Cards for a browser, which has no plugin code: the frontends of this program render them, and
//! the browser is handed the result.
//!
//! A loaded frontend renders on a thread of its own ([`super::visuals`]), and its answer to the
//! exact payload is waited for. An adapter that is part of this program renders where it is
//! called: on a worker, one card of a plugin at a time, so that a slow one holds up no others.
//!
//! Key hints are left out: no key that is pressed in a browser reaches an adapter.

use std::collections::BTreeMap;
use std::hash::{Hash as _, Hasher as _};
use std::sync::{Arc, Mutex};

use bcode_plugin::PluginVisualAdapterRoute;
use bcode_plugin_models::tui_card::contract::{Card, CardAnswer, CardRequest};
use bcode_plugin_sdk::tui::portable::{RenderedVisual, visual};
use bcode_plugin_sdk::tui::{
    PluginTuiDiffLayout, PluginTuiTheme, PluginTuiVisual, PluginTuiVisualRenderContext,
};

use super::visuals::RemoteCard;
use super::{PluginTuiPresentation, VisualRoute};

/// Most columns of a card.
const MAX_COLUMNS: u16 = 1024;

/// What the plugins of a presentation show of tools, for a browser.
#[derive(Clone)]
pub struct BrowserCards(Arc<Cards>);

struct Cards {
    presentation: PluginTuiPresentation,
    theme: PluginTuiTheme,
    diff_layout: PluginTuiDiffLayout,
    /// Plugins whose adapters are part of this program, each of which renders one card at a time.
    turns: Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl std::fmt::Debug for BrowserCards {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserCards")
            .field("presentation", &self.0.presentation)
            .finish_non_exhaustive()
    }
}

impl BrowserCards {
    /// Cards of `presentation` in the look that `config` gives the terminal.
    #[must_use]
    pub fn new(
        presentation: PluginTuiPresentation,
        config: &bcode_config::TuiConfig,
        theme: &crate::theme::PresentedTheme,
    ) -> Self {
        Self(Arc::new(Cards {
            presentation,
            theme: crate::render::plugin_theme(theme, config),
            diff_layout: crate::plugin_surface_host::plugin_diff_layout(config.diff_viewer),
            turns: Mutex::default(),
        }))
    }

    /// What the first plugin that takes the payload shows of it. All of `request` is untrusted.
    /// `reader` tells the cards of one session from those of another.
    ///
    /// Waits for as long as the plugin renders: the caller limits that.
    ///
    /// # Errors
    /// Fails if the request is out of bounds.
    pub async fn show(
        &self,
        reader: &str,
        request: CardRequest,
    ) -> Result<CardAnswer, &'static str> {
        let question = Arc::new(Question::new(&self.0, reader, request)?);
        let mut answers = self.0.presentation.visual_answers();
        loop {
            // Before asking: an answer that comes after that is a change to wait for.
            if let Some(answers) = &mut answers {
                answers.borrow_and_update();
            }
            self.0.presentation.discard_visual_answers();
            match self.ask(&question).await {
                Asked::Shown(card) => {
                    return Ok(CardAnswer {
                        supported: true,
                        card: Some(*card),
                    });
                }
                Asked::Declined { supported } => return Ok(declined(supported)),
                Asked::Waiting => {}
            }
            // Only loaded frontends are waited for, and those count their answers.
            let ended = match &mut answers {
                Some(answers) => answers.changed().await.is_err(),
                None => true,
            };
            if ended {
                return Ok(declined(false));
            }
        }
    }

    #[cfg(test)]
    pub(super) fn presentation(&self) -> &PluginTuiPresentation {
        &self.0.presentation
    }

    async fn ask(&self, question: &Arc<Question>) -> Asked {
        let request = &question.request;
        let routes = self.0.presentation.visual_routes(
            &request.schema,
            request.schema_version,
            request.producer_plugin_id.as_deref(),
        );
        let supported = !routes.is_empty();
        for route in routes {
            let shown = match self.0.presentation.renderer(&route) {
                Some(VisualRoute::Loaded(cards)) => {
                    let (shown, current) = cards.show_current(
                        &question.card,
                        &request.invocation_id,
                        (&route.adapter_id, &route.schema),
                        &request.payload,
                        &question.context,
                        None,
                    );
                    if !current {
                        return Asked::Waiting;
                    }
                    match shown {
                        RemoteCard::Shown(visual) => Some(*visual),
                        RemoteCard::Placeholder | RemoteCard::Declined => None,
                    }
                }
                Some(VisualRoute::Bundled) => self.render_here(&route, question).await,
                None => None,
            };
            if let Some(card) = shown.and_then(|shown| card(route, shown)) {
                return Asked::Shown(Box::new(card));
            }
        }
        Asked::Declined { supported }
    }

    /// What an adapter of this program shows.
    async fn render_here(
        &self,
        route: &PluginVisualAdapterRoute,
        question: &Arc<Question>,
    ) -> Option<PluginTuiVisual> {
        let turn = Arc::clone(
            self.0
                .turns
                .lock()
                .ok()?
                .entry(route.plugin_id.clone())
                .or_default(),
        );
        // The worker has the turn, also if nobody waits for it any longer.
        let turn = turn.lock_owned().await;
        let (cards, route, question) = (Arc::clone(&self.0), route.clone(), Arc::clone(question));
        let plugin = route.plugin_id.clone();
        let rendered = tokio::task::spawn_blocking(move || {
            let _turn = turn;
            cards
                .presentation
                .registry(&route.plugin_id)?
                .render_visual(
                    &route.adapter_id,
                    &route.schema,
                    &question.request.payload,
                    &question.context,
                    None,
                )
        })
        .await;
        rendered.unwrap_or_else(|error| {
            tracing::warn!("a card of plugin '{plugin}' failed: {error}");
            None
        })
    }
}

const fn declined(supported: bool) -> CardAnswer {
    CardAnswer {
        supported,
        card: None,
    }
}

enum Asked {
    Shown(Box<Card>),
    Declined {
        /// Whether there is an adapter for the schema.
        supported: bool,
    },
    /// A frontend renders the payload, or did something else until now.
    Waiting,
}

/// One payload, ready to be asked about.
struct Question {
    /// Identity of the card. Two that ask at once, perhaps with an older and a newer payload, do
    /// not replace what the other one waits for.
    card: String,
    request: CardRequest,
    context: PluginTuiVisualRenderContext,
}

impl Question {
    fn new(cards: &Cards, reader: &str, request: CardRequest) -> Result<Self, &'static str> {
        if request.width == 0 || request.width > MAX_COLUMNS {
            return Err("invalid card width");
        }
        let mut context = PluginTuiVisualRenderContext::new(request.width, cards.diff_layout, None)
            .with_theme(cards.theme);
        if let Some(presentation) = &request.presentation {
            let presentation = serde_json::from_value(presentation.clone())
                .map_err(|_| "invalid card presentation")?;
            context = context.with_presentation(presentation);
        }
        if let Some(live) = request.streaming_live {
            context = context.with_streaming_live(live.into());
        }
        let mut payload = std::hash::DefaultHasher::new();
        request.payload.hash(&mut payload);
        let payload = payload.finish();
        Ok(Self {
            card: format!(
                "browser {reader} {} {} {payload:x}",
                request.width, request.card
            ),
            request,
            context,
        })
    }
}

/// `shown` as the browser gets it. `None` if it has no JSON.
fn card(route: PluginVisualAdapterRoute, mut shown: PluginTuiVisual) -> Option<Card> {
    shown.page = shown.page.filter(|page| {
        page.html
            .as_ref()
            .is_none_or(|html| html.len() <= bcode_page::MAX_INLINE_RENDER_BYTES)
    });
    let visual = visual(&RenderedVisual {
        revision: 0,
        visual: shown,
    })
    .ok()?;
    Some(Card {
        plugin_id: route.plugin_id,
        adapter_id: route.adapter_id,
        visual,
    })
}
