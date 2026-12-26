//! Sharing the guide and choosing how it is written: copying a section or the whole guide as
//! markdown, exporting it to a file through the markdown file publisher, and asking for a
//! walkthrough with a chosen template.
//!
//! * **Copy.** `y` in the guide panel copies the current section; "Guide: Copy as markdown"
//!   copies the whole version. Citations of GitHub pull request sources link to their
//!   permalinks; others name their path, lines, and short commit.
//! * **Export.** "Guide: Export to file" writes the same markdown with the built-in
//!   `markdown_file` publisher to `.bcode/guides/<guide>-v<N>.md` in the repository; the
//!   publisher keeps the path inside the repository.
//! * **Browser.** "Guide: Open in browser" renders the whole version as one HTML page (every
//!   section, citations linking to their excerpts) and asks the page plugin to serve it on its
//!   own localhost origin, under the same capability token and content security policy as any
//!   page (network off, scripts as `[page] js` allows). Without the plugin it writes a
//!   self-contained file to the temporary directory and opens that.
//! * **Template.** "Guide: walk me through this review, with a template…" lists the built-in
//!   and configured templates; choosing one puts the request with that template in the
//!   assistant's input for the reviewer to add directions.

use super::ReviewSurface;
use crate::action::Action;
use crate::assistant::LinkRequest;
use crate::context::UiContext;
use crate::loader::Message;
use crate::palette::{OverlayEntry, OverlayKind};
use crate::services::{ReviewServices, SubmitBundle};
use bcode_code_review::guide::export::{
    ExportOptions, LinkStyle, forge_repositories, render_markdown,
};
use bcode_code_review::guide::template::{BUILT_IN, resolve_template};
use bcode_code_review_models::{PublishBundleRequest, ReviewBundle, ReviewTarget};
use bmux_tui_components::status_bar::StatusSeverity;
use std::path::PathBuf;

/// Action id prefix of a template chosen from the template menu (followed by its name).
pub const GUIDE_TEMPLATE_PREFIX: &str = "guide_template:";
/// The start of the message asking for a walkthrough with a template (followed by its name).
pub const WALKTHROUGH_TEMPLATE: &str = "Walk me through this review using the ";
/// Folder in the repository guide exports are written to.
pub const EXPORT_DIR: &str = ".bcode/guides";
/// Publisher guide exports are written with.
const EXPORT_PUBLISHER: &str = "markdown_file";

/// The message asking for a walkthrough with `template`, for the reviewer to add directions.
#[must_use]
pub fn walkthrough_with(template: &str) -> String {
    format!("{WALKTHROUGH_TEMPLATE}{template} template. Directions: ")
}

impl ReviewSurface {
    /// The guide's sharing and template actions. `None` for other actions.
    pub(super) fn guide_share_action(&mut self, action: &str, host: &UiContext) -> Option<Action> {
        if let Some(name) = action.strip_prefix(GUIDE_TEMPLATE_PREFIX) {
            self.walk_me_through_with(name);
            return Some(Action::Redraw);
        }
        match action {
            "guide_walkthrough_template" => self.open_template_menu(),
            "guide_copy_all" => self.guide_copy_markdown(false),
            "guide_export" => self.guide_export(host),
            "guide_open_browser" => self.guide_open_browser(host),
            _ => return None,
        }
        Some(Action::Redraw)
    }

    /// The guide on screen as markdown: the current section (`section`) or the whole version.
    /// `None` without a guide.
    pub(super) fn guide_markdown(&self, section: bool) -> Option<String> {
        let active = self.guide.state.active.as_ref()?;
        let sections = if section {
            vec![active.current()?.id.clone()]
        } else {
            Vec::new()
        };
        let repositories = self
            .workspace
            .as_ref()
            .map_or_default(|workspace| forge_repositories(&workspace.sources));
        Some(render_markdown(
            &active.version,
            &ExportOptions {
                title: &active.guide.title,
                repositories,
                links: LinkStyle::Permalink,
                include_unverified: true,
                sections,
            },
        ))
    }

    /// Copy the current section (`section`) or the whole guide as markdown.
    pub(super) fn guide_copy_markdown(&mut self, section: bool) {
        match self.guide_markdown(section) {
            Some(markdown) => {
                self.clipboard = Some((markdown, if section { "guide section" } else { "guide" }));
            }
            None => self.no_guide(),
        }
    }

    /// Write the guide as markdown to the repository through the markdown file publisher.
    fn guide_export(&mut self, host: &UiContext) {
        let Some(markdown) = self.guide_markdown(false) else {
            self.no_guide();
            return;
        };
        let Some(active) = self.guide.state.active.as_ref() else {
            return;
        };
        let file = format!(
            "{EXPORT_DIR}/{}-v{}.md",
            safe_file_name(&active.guide.guide_id),
            active.version.version
        );
        let (repo_root, review_id) = self.workspace.as_ref().map_or_else(
            || (self.repo_path.clone(), String::new()),
            |workspace| {
                (
                    std::path::PathBuf::from(&workspace.repo_root),
                    workspace.id.clone(),
                )
            },
        );
        let bundle = ReviewBundle {
            review_id,
            title: active.guide.title.clone(),
            repo_root: repo_root.display().to_string(),
            target: ReviewTarget::Repository,
            files: Vec::new(),
            surfaces: Vec::new(),
            threads: Vec::new(),
            generated_at_ms: 0,
            head_oid: None,
            pull_request: None,
        };
        let services = self.services.clone();
        let inbox = self.inbox.clone();
        self.set_status(
            format!("exporting the guide to {file}…"),
            StatusSeverity::Info,
        );
        host.spawn(Box::pin(async move {
            let result = export(&services, bundle, markdown, file).await;
            inbox.push(Message::GuideExported(result));
        }));
    }

    /// The guide on screen as one HTML page, ready to serve. `None` without a guide.
    pub(super) fn guide_page(&self) -> Option<bcode_page::models::PageRef> {
        let active = self.guide.state.active.as_ref()?;
        let repositories = self
            .workspace
            .as_ref()
            .map_or_default(|workspace| forge_repositories(&workspace.sources));
        let html = bcode_code_review::guide::export::render_html(
            &active.version,
            &ExportOptions {
                title: &active.guide.title,
                repositories,
                links: LinkStyle::Permalink,
                include_unverified: true,
                sections: Vec::new(),
            },
        );
        let id = safe_file_name(&format!(
            "guide-{}-v{}",
            active.guide.guide_id, active.version.version
        ));
        let id = bcode_page::models::PageId::new(
            id.replace('.', "-").chars().take(64).collect::<String>(),
        )
        .or_else(|_| bcode_page::models::PageId::new("guide"))
        .ok()?;
        Some(bcode_page::page_ref(
            id,
            None,
            Some(active.guide.title.clone()),
            guide_page_policy(),
            &html,
            &std::collections::BTreeMap::new(),
        ))
    }

    /// Open the whole guide in a browser: served by the page plugin, else as a file. Its
    /// diagrams are drawn first (off the screen's thread) in both color schemes, so the page
    /// shows them without scripts.
    fn guide_open_browser(&mut self, host: &UiContext) {
        let Some(page) = self.guide_page() else {
            self.no_guide();
            return;
        };
        let services = self.services.clone();
        let inbox = self.inbox.clone();
        let worker = self.guide.html.worker();
        // The palettes of the page's own stylesheet (`export::render_html`).
        let (light, dark) = (
            bcode_page::style::PagePalette::light(),
            bcode_page::style::PagePalette::dark(),
        );
        self.set_status("opening the guide in a browser…", StatusSeverity::Info);
        host.spawn(Box::pin(async move {
            let page = match worker {
                Some(worker) => {
                    let original = page.clone();
                    tokio::task::spawn_blocking(move || {
                        worker.diagrams().expand_schemes(&page, &light, &dark)
                    })
                    .await
                    .unwrap_or(original)
                }
                None => page,
            };
            let result = open_page(&services, page).await;
            inbox.push(Message::GuideOpened(result));
        }));
    }

    /// Opening the guide in a browser finished: say where, or why it did not.
    pub(super) fn guide_opened(&mut self, result: Result<String, String>) {
        match result {
            Ok(target) => self.set_status(
                format!("opened the guide in the browser: {target}"),
                StatusSeverity::Info,
            ),
            Err(error) => self.set_status(
                format!("could not open the guide in a browser: {error}"),
                StatusSeverity::Warning,
            ),
        }
    }

    /// A guide export finished: say where it went, or why it did not.
    pub(super) fn guide_exported(&mut self, result: Result<String, String>) {
        match result {
            Ok(path) => self.set_status(
                format!("exported the guide to {path}"),
                StatusSeverity::Info,
            ),
            Err(error) => self.set_status(
                format!("could not export the guide: {error}"),
                StatusSeverity::Warning,
            ),
        }
    }

    /// The templates a walkthrough can use, in a menu: the built-in ones, then the configured
    /// ones, each with the sections it requires.
    fn open_template_menu(&mut self) {
        let config = self.services.guide_config();
        let mut names: Vec<String> = BUILT_IN.map(str::to_owned).to_vec();
        names.extend(config.templates.keys().cloned());
        let entries = names
            .into_iter()
            .map(|name| {
                let label = resolve_template(&config, Some(&name), false).map_or_else(
                    |error| format!("{name} · {error}"),
                    |template| {
                        format!(
                            "{name} · requires {}",
                            template.required_sections.join(", ")
                        )
                    },
                );
                OverlayEntry {
                    action: Some(format!("{GUIDE_TEMPLATE_PREFIX}{name}")),
                    label,
                    keys: String::new(),
                }
            })
            .collect();
        self.overlay = Some(crate::palette::Overlay::new(
            OverlayKind::Menu,
            entries,
            &self.theme,
        ));
    }

    /// Put the walkthrough request with `template` in the assistant's input.
    fn walk_me_through_with(&mut self, template: &str) {
        self.link.requests.push(LinkRequest::Message {
            text: walkthrough_with(template),
            send: false,
        });
        self.set_status(
            format!("add your directions for the {template} walkthrough and press enter"),
            StatusSeverity::Info,
        );
    }
}

/// The policy of a guide page opened in a browser: its sections' scripts run as `[page] js`
/// allows (the same setting the guide panel follows), and it reaches no network.
fn guide_page_policy() -> bcode_page::models::PagePolicy {
    bcode_page::models::PagePolicy {
        js: if crate::guide::html_body::scripts_enabled() {
            bcode_page::models::ScriptPolicy::On
        } else {
            bcode_page::models::ScriptPolicy::Off
        },
        network: bcode_page::models::NetworkPolicy::Deny,
        storage: bcode_page::models::StoragePolicy::Memory,
        open: bcode_page::models::PageOpen::Browser,
    }
}

/// Open `page` in a browser: the page plugin serves it on its own origin (`page/v1`
/// `serve`), or, when no plugin serves pages, a self-contained export in the temporary
/// directory. Returns what was opened.
async fn open_page(
    services: &ReviewServices,
    page: bcode_page::models::PageRef,
) -> Result<String, String> {
    use bcode_page::models::{PAGE_PLUGIN_ID, contract};
    let host = services.host();
    let serving = host
        .plugins_serving(contract::INTERFACE_ID_STR.to_owned())
        .await
        .unwrap_or_default();
    let served = if serving.iter().any(|plugin| plugin == PAGE_PLUGIN_ID)
        && let Ok(page_json) = serde_json::to_value(&page)
        && let Ok(response) = services
            .call_plugin::<contract::client::ServeEndpoint>(
                PAGE_PLUGIN_ID,
                &contract::client::ServeRequest {
                    request: contract::ServePageRequest {
                        page: page_json,
                        // A guide belongs to a review, not to a session: it sends no messages.
                        session_id: None,
                    },
                },
            )
            .await
    {
        Some(response.url)
    } else {
        None
    };
    let target = if let Some(url) = served {
        url
    } else {
        let html = page
            .html
            .as_deref()
            .ok_or_else(|| "the guide is too large to open as one page".to_owned())?;
        let file = std::env::temp_dir().join(format!("bcode-{}.html", page.page_id));
        let export =
            bcode_page::export_html(html, &std::collections::BTreeMap::new(), &page.policy);
        std::fs::write(&file, export).map_err(|error| error.to_string())?;
        format!("file://{}", file.display())
    };
    host.open_external(&target).map_err(|error| error.message)?;
    Ok(target)
}

/// Submit `markdown` to the markdown file publisher at `file` (relative to the repository).
async fn export(
    services: &ReviewServices,
    bundle: ReviewBundle,
    markdown: String,
    file: String,
) -> Result<String, String> {
    let response = services
        .call(SubmitBundle(PublishBundleRequest {
            publisher_id: EXPORT_PUBLISHER.to_owned(),
            bundle,
            options: serde_json::json!({ "document": markdown, "output_path": file }),
        }))
        .await
        .map_err(|error| error.message)?;
    Ok(response
        .output
        .map_or(file, |output| PathBuf::from(output).display().to_string()))
}

/// `id` with only letters, digits, `-`, `_` and `.` kept (others become `-`).
fn safe_file_name(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect()
}
