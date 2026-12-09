//! Diagrams drawn with the built-in Mermaid ([`bcode_page::builtin::MERMAID`]).
//!
//! A page's diagram blocks (`<pre class="mermaid">`, see [`bcode_page::diagrams`]) are drawn
//! to SVG before the page loads, so the page itself needs no script: the SVG is laid out and
//! rasterized like any inline SVG, in the terminal, a browser view and an export alike.
//!
//! * **One renderer per worker.** [`DiagramRenderer`] keeps one document with Mermaid loaded
//!   from the binary (no fetch, no approval, no network), so the bundle is evaluated once and
//!   each diagram is one `mermaid.render` call. Diagrams draw one at a time on that document.
//! * **Off the draw path.** Hosts reach it through [`crate::PageLayoutWorker::layout`] and live
//!   jobs, which run on blocking tasks.
//! * **Cached by content.** Drawings are kept by the digest of their source and theme
//!   (bounded), and expanded pages by their rendering key, so a section laid out again at
//!   another width or redrawn reuses them.
//! * **Theme.** The page's diagram theme ([`bcode_page::style::apply`]) colors the drawing;
//!   without one, a neutral light or dark palette does.
//! * **Fallback.** A diagram Mermaid cannot draw keeps its source, captioned with the reason;
//!   without graphics, pages keep their sources as text.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use bcode_page::diagrams::Drawn;
use bcode_page_models::{PageId, PagePolicy, PageRef};

/// Drawings kept at most.
pub const MAX_CACHED_DRAWINGS: usize = 128;
/// Expanded pages kept at most.
pub const MAX_CACHED_PAGES: usize = 32;
/// Longest a diagram may take to draw.
pub const DRAW_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest the Mermaid bundle may take to evaluate in one script turn (unoptimized builds are
/// much slower than release builds).
pub const LOAD_TURN_MS: u64 = 300_000;
/// Longest diagram source drawn, in bytes; longer ones keep their source.
pub const MAX_SOURCE_BYTES: usize = 64 * 1024;

const RENDERER_PAGE: &str = "bcode-diagrams";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The renderer document and the next diagram number.
struct Loaded {
    document: Arc<bmux_html::Document>,
    next: u64,
    epoch: Instant,
}

/// Draws diagram sources to SVG on one document running the built-in Mermaid.
pub struct DiagramRenderer {
    engine: bmux_html::HtmlEngine,
    libraries: Arc<crate::libraries::PageLibraries>,
    limits: bmux_html::models::ResourceLimits,
    loaded: Mutex<Option<Result<Loaded, String>>>,
    drawings: Mutex<Vec<(String, Drawn)>>,
    pages: Mutex<Vec<(String, Arc<PageRef>)>>,
}

impl std::fmt::Debug for DiagramRenderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiagramRenderer").finish_non_exhaustive()
    }
}

/// The page that loads Mermaid.
fn renderer_page() -> PageRef {
    let html = format!(
        "<!doctype html><html><body><div id=\"bcode-diagrams\"></div><script src=\"{}\"></script></body></html>",
        bcode_page::builtin::MERMAID.path
    );
    bcode_page::page_ref_with_libraries(
        PageId::new(RENDERER_PAGE).unwrap_or_else(|_| unreachable!("a valid page id")),
        None,
        Some("Diagrams".to_owned()),
        PagePolicy::default(),
        &html,
        &BTreeMap::new(),
        vec![bcode_page::builtin::MERMAID.page_library()],
    )
}

impl DiagramRenderer {
    /// A renderer on `engine`, whose assets `libraries` resolves, with `limits` (the script
    /// turn is raised so the bundle can evaluate).
    #[must_use]
    pub fn new(
        engine: bmux_html::HtmlEngine,
        libraries: Arc<crate::libraries::PageLibraries>,
        limits: bmux_html::models::ResourceLimits,
    ) -> Self {
        Self {
            engine,
            libraries,
            limits: bmux_html::models::ResourceLimits {
                script_turn_ms: limits.script_turn_ms.max(LOAD_TURN_MS),
                ..limits
            },
            loaded: Mutex::new(None),
            drawings: Mutex::new(Vec::new()),
            pages: Mutex::new(Vec::new()),
        }
    }

    fn load(&self) -> Result<Loaded, String> {
        let page = renderer_page();
        let base = crate::live::document_base(&page);
        let libraries = self.libraries.load(None, &page)?;
        self.libraries.register(&base, &libraries);
        let policy = bmux_html::models::PagePolicy {
            script: bmux_html::models::ScriptPolicy::On,
            network: bmux_html::models::NetworkPolicy::Deny,
            limits: self.limits,
        };
        let html = page.html.as_deref().unwrap_or_default();
        let document = self
            .engine
            .load(html, Some(&base), policy)
            .map_err(|error| error.to_string())?;
        let epoch = Instant::now();
        let _ = document.layout(bmux_html::models::Viewport::new(120, crate::VIEWPORT_ROWS));
        let mut ready = false;
        for frame in 1..=20_u64 {
            let _ = document.tick(Duration::from_millis(frame * 16));
            if document
                .evaluate("String(typeof mermaid !== 'undefined' && typeof mermaid.render === 'function')")
                .is_ok_and(|value| value == "true")
            {
                ready = true;
                break;
            }
        }
        if !ready {
            let console = document.take_console().unwrap_or_default();
            return Err(format!(
                "the built-in Mermaid did not load{}",
                console
                    .last()
                    .map(|message| format!(": {}", message.text))
                    .unwrap_or_default()
            ));
        }
        Ok(Loaded {
            document: Arc::new(document),
            next: 0,
            epoch,
        })
    }

    /// `source` drawn as SVG with Mermaid configuration `config` (JSON), or why it was not.
    pub fn draw(&self, source: &str, config: &str) -> Drawn {
        let key = bcode_page::sha256_hex(format!("{config}\n{source}").as_bytes());
        if let Some(drawn) = self.cached(&key) {
            return drawn;
        }
        let drawn = self.draw_uncached(source, config);
        if matches!(drawn, Drawn::Svg(_))
            || matches!(&drawn, Drawn::Failed(reason) if !reason.contains("did not load"))
        {
            let mut drawings = lock(&self.drawings);
            drawings.retain(|(cached, _)| *cached != key);
            drawings.push((key, drawn.clone()));
            while drawings.len() > MAX_CACHED_DRAWINGS {
                drawings.remove(0);
            }
            drop(drawings);
        }
        drawn
    }

    fn cached(&self, key: &str) -> Option<Drawn> {
        let mut drawings = lock(&self.drawings);
        let position = drawings.iter().position(|(cached, _)| cached == key)?;
        let entry = drawings.remove(position);
        let drawn = entry.1.clone();
        drawings.push(entry);
        drop(drawings);
        Some(drawn)
    }

    fn draw_uncached(&self, source: &str, config: &str) -> Drawn {
        if source.len() > MAX_SOURCE_BYTES {
            return Drawn::Failed(format!(
                "the diagram is longer than {MAX_SOURCE_BYTES} bytes"
            ));
        }
        let mut loaded = lock(&self.loaded);
        let usable = match loaded.as_ref() {
            Some(Ok(state)) => !state.document.crashed(),
            Some(Err(_)) => true,
            None => false,
        };
        if !usable {
            *loaded = Some(self.load());
        }
        let state = match loaded.as_mut() {
            Some(Ok(state)) => state,
            Some(Err(error)) => return Drawn::Failed(error.clone()),
            None => return Drawn::Failed("the built-in Mermaid did not load".to_owned()),
        };
        state.next += 1;
        let drawn = run(state, source, config);
        drop(loaded);
        drawn
    }

    /// `page` with its diagram blocks drawn (cached by its rendering key), or `page` itself
    /// when it has none.
    #[must_use]
    pub fn expand(&self, page: &Arc<PageRef>, dark: bool) -> Arc<PageRef> {
        let Some(html) = page.html.as_deref() else {
            return Arc::clone(page);
        };
        let blocks = bcode_page::diagrams::find(html);
        if blocks.is_empty() {
            return Arc::clone(page);
        }
        let key = format!("{}#{dark}", page.render_key());
        {
            let pages = lock(&self.pages);
            if let Some((_, expanded)) = pages.iter().find(|(cached, _)| *cached == key) {
                return Arc::clone(expanded);
            }
        }
        let config = bcode_page::diagrams::theme(html).unwrap_or_else(|| {
            if dark {
                bcode_page::style::PagePalette::dark()
            } else {
                bcode_page::style::PagePalette::light()
            }
            .mermaid_config()
        });
        let drawn: Vec<Drawn> = blocks
            .iter()
            .map(|block| self.draw(&block.source, &config))
            .collect();
        let replaced = bcode_page::diagrams::replace(html, &drawn);
        let mut expanded = (**page).clone();
        expanded.html_digest = bcode_page::sha256_hex(replaced.as_bytes());
        expanded.html = Some(replaced);
        let expanded = Arc::new(expanded);
        let mut pages = lock(&self.pages);
        pages.push((key, Arc::clone(&expanded)));
        while pages.len() > MAX_CACHED_PAGES {
            pages.remove(0);
        }
        drop(pages);
        expanded
    }
}

impl DiagramRenderer {
    /// `page` with its diagram blocks drawn in both `light` and `dark` palettes, for a reader
    /// whose color scheme is not known (a browser view or an export): each block becomes both
    /// drawings ([`bcode_page::style::schemed_diagram`]), and the page's browser stylesheet
    /// shows one. `page` itself when it has none.
    #[must_use]
    pub fn expand_schemes(
        &self,
        page: &PageRef,
        light: &bcode_page::style::PagePalette,
        dark: &bcode_page::style::PagePalette,
    ) -> PageRef {
        let Some(html) = page.html.as_deref() else {
            return page.clone();
        };
        let blocks = bcode_page::diagrams::find(html);
        if blocks.is_empty() {
            return page.clone();
        }
        let (light, dark) = (light.mermaid_config(), dark.mermaid_config());
        let drawn: Vec<Drawn> = blocks
            .iter()
            .map(|block| {
                match (
                    self.draw(&block.source, &light),
                    self.draw(&block.source, &dark),
                ) {
                    (Drawn::Svg(light), Drawn::Svg(dark)) => {
                        Drawn::Svg(bcode_page::style::schemed_diagram(&light, &dark))
                    }
                    (Drawn::Failed(reason), _) | (_, Drawn::Failed(reason)) => {
                        Drawn::Failed(reason)
                    }
                }
            })
            .collect();
        let replaced = bcode_page::diagrams::replace(html, &drawn);
        let mut expanded = page.clone();
        expanded.html_digest = bcode_page::sha256_hex(replaced.as_bytes());
        expanded.html = Some(replaced);
        expanded
    }
}

/// Draw `source` with Mermaid configuration `config` on the loaded renderer document.
fn run(state: &Loaded, source: &str, config: &str) -> Drawn {
    let number = state.next;
    let source_json = serde_json::to_string(source).unwrap_or_else(|_| "\"\"".to_owned());
    let config = if serde_json::from_str::<serde_json::Value>(config).is_ok() {
        config.to_owned()
    } else {
        bcode_page::style::PagePalette::dark().mermaid_config()
    };
    let start = format!(
        "(function(){{window.__bcd=window.__bcd||{{}};var k={number};\
         var done=function(v){{window.__bcd[k]=v;}};\
         var fail=function(e){{done({{error:String((e&&(e.message||e.str))||e)}});}};\
         try{{mermaid.initialize({config});\
         mermaid.render('bcd{number}',{source_json}).then(function(r){{done({{svg:r.svg}});}},fail);}}\
         catch(e){{fail(e);}}}})();'started'"
    );
    if let Err(error) = state.document.evaluate(&start) {
        return Drawn::Failed(error.to_string());
    }
    let read = format!(
        "(function(){{var r=(window.__bcd||{{}})[{number}];if(!r)return '';delete window.__bcd[{number}];return JSON.stringify(r);}})()"
    );
    let deadline = Instant::now() + DRAW_TIMEOUT;
    loop {
        match state.document.evaluate(&read) {
            Ok(value) if !value.is_empty() => {
                let _ = state.document.take_console();
                return outcome(&value);
            }
            Ok(_) => {}
            Err(error) => return Drawn::Failed(error.to_string()),
        }
        if Instant::now() > deadline {
            return Drawn::Failed("drawing the diagram took too long".to_owned());
        }
        let now = state.epoch.elapsed() + Duration::from_millis(16);
        if let Err(error) = state.document.tick(now) {
            return Drawn::Failed(error.to_string());
        }
    }
}

/// A drawing from the renderer's JSON answer.
fn outcome(value: &str) -> Drawn {
    let parsed: serde_json::Value = match serde_json::from_str(value) {
        Ok(parsed) => parsed,
        Err(error) => return Drawn::Failed(error.to_string()),
    };
    if let Some(svg) = parsed["svg"].as_str().filter(|svg| svg.contains("<svg")) {
        return Drawn::Svg(svg.to_owned());
    }
    let reason = parsed["error"]
        .as_str()
        .unwrap_or("Mermaid drew nothing")
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned();
    Drawn::Failed(bcode_page::bounded(&reason, 300))
}

#[cfg(test)]
mod tests;
