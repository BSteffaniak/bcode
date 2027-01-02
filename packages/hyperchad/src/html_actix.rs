//! HTML/Actix backend construction for the Bcode `HyperChad` application.

mod context;
mod tui_assets;

pub use tui_assets::{TUI_ASSET_FILES, TuiAssets, build_tui_launch_url};

pub use self::context::HtmlActixPresentationContext;
use std::net::IpAddr;
use std::sync::LazyLock;

use bcode_client::ClientError;
use bcode_session_models::SessionSummary;
use bcode_session_view_models::SessionViewSnapshot;
use hyperchad::app::{App, AppBuilder, renderer::DefaultRenderer};
use hyperchad::color::Color;

use crate::{HyperChadAppState, router, router_from_state};

static BACKGROUND_COLOR: LazyLock<Color> = LazyLock::new(|| Color::from_hex("#0d1117"));

const ACCESSIBILITY_CSS: &str = r#"
:where(a, button, input, select, textarea, summary):focus-visible {
    outline: 3px solid #58a6ff;
    outline-offset: 3px;
}
:where(button, input:not([type="hidden"]), select, summary) {
    min-height: 44px;
}
:where(button, input:not([type="hidden"]), select, textarea, summary) {
    min-width: 44px;
}
:where(button, input, select, textarea) {
    font: inherit;
}
textarea {
    min-height: 88px;
    resize: vertical;
}
html, body {
    margin: 0;
    max-width: 100%;
    overflow-x: hidden;
}
*, *::before, *::after {
    box-sizing: border-box;
}
#bcode-web-shell, #bcode-application-content, #application-layout, #conversation-main {
    max-width: 100%;
    min-width: 0;
}
#application-layout > *, #conversation-main > * {
    min-width: 0;
}
@media (max-width: 900px) {
    #application-layout {
        flex-direction: column;
    }
    #session-navigation, #conversation-main {
        width: 100%;
    }
}
@media (max-width: 600px) {
    #bcode-web-shell {
        padding: 16px;
    }
    button, input, select, textarea {
        max-width: 100%;
    }
}
:where(pre, code) {
    max-width: 100%;
    overflow-x: auto;
    overflow-wrap: anywhere;
    white-space: pre-wrap;
    word-break: break-word;
}
:where(p, li, dd, blockquote, a) {
    overflow-wrap: anywhere;
}
img {
    height: auto;
    max-width: 100%;
}
[data-hc-load-failed]::before {
    content: "Connection lost. This page may be out of date.";
    position: fixed;
    top: 0;
    left: 0;
    right: 0;
    z-index: 1;
    padding: 8px;
    background: #3d1d20;
    color: #f0f6fc;
    text-align: center;
    pointer-events: none;
}
#composer-slash-completions:empty {
    display: none;
}
#composer-slash-completions {
    display: flex;
    flex-direction: column;
    gap: 4px;
    padding: 6px;
    border: 1px solid #30363d;
    border-radius: 6px;
    background: #161b22;
}
#composer-slash-completions button[data-slash-insert] {
    text-align: left;
    padding: 6px 10px;
    border: 1px solid #30363d;
    border-radius: 4px;
    background: #0d1117;
    color: #e6edf3;
    cursor: pointer;
}
#composer-slash-completions button[data-slash-active="true"] {
    border-color: #58a6ff;
    background: #1f2a38;
}
"#;

const COMPOSER_SLASH_COMPLETION_JS: &str = r"
(() => {
    if (typeof document === 'undefined') return;
    let activeIndex = 0;

    function catalogCommands() {
        const nodes = document.querySelectorAll('#web-commands-list [data-slash-command]');
        const out = [];
        for (const node of nodes) {
            const name = node.getAttribute('data-slash-command') || '';
            if (!name) continue;
            const aliases = (node.getAttribute('data-slash-aliases') || '')
                .split(',')
                .map((item) => item.trim())
                .filter(Boolean);
            out.push({
                name,
                aliases,
                takesArgs: node.getAttribute('data-slash-takes-args') === 'true',
                usage: node.getAttribute('data-slash-usage') || '/' + name,
                description: node.getAttribute('data-slash-description') || '',
            });
        }
        return out;
    }

    function insertCommand(textarea, name, takesArgs) {
        const value = '/' + name + (takesArgs ? ' ' : '');
        textarea.value = value;
        textarea.focus();
        if (typeof textarea.setSelectionRange === 'function') {
            textarea.setSelectionRange(value.length, value.length);
        }
        clearCompletions();
    }

    function clearCompletions() {
        const list = document.getElementById('composer-slash-completions');
        if (list) list.replaceChildren();
        activeIndex = 0;
    }

    function matchingCommands(text) {
        const trimmed = text.trimStart();
        if (!trimmed.startsWith('/')) return [];
        const body = trimmed.slice(1);
        if (/\s/.test(body)) return [];
        const prefix = body.toLowerCase();
        const matches = [];
        for (const cmd of catalogCommands()) {
            const hit =
                cmd.name.toLowerCase().startsWith(prefix) ||
                cmd.aliases.some((alias) => alias.toLowerCase().startsWith(prefix));
            if (hit) {
                matches.push(cmd);
                if (matches.length >= 8) break;
            }
        }
        return matches;
    }

    function renderCompletions(textarea) {
        const list = document.getElementById('composer-slash-completions');
        if (!list) return;
        const matches = matchingCommands(textarea.value);
        list.replaceChildren();
        if (matches.length === 0) {
            activeIndex = 0;
            return;
        }
        if (activeIndex >= matches.length) activeIndex = 0;
        matches.forEach((cmd, index) => {
            const button = document.createElement('button');
            button.type = 'button';
            button.setAttribute('data-slash-insert', cmd.name);
            button.setAttribute('data-slash-takes-args', cmd.takesArgs ? 'true' : 'false');
            button.setAttribute('data-slash-active', index === activeIndex ? 'true' : 'false');
            button.textContent = cmd.description
                ? cmd.usage + ' — ' + cmd.description
                : cmd.usage;
            list.appendChild(button);
        });
    }

    document.addEventListener('input', (event) => {
        const target = event.target;
        if (target && target.id === 'composer-message') {
            activeIndex = 0;
            renderCompletions(target);
        }
    });

    document.addEventListener('keydown', (event) => {
        const target = event.target;
        if (!target || target.id !== 'composer-message') return;
        const list = document.getElementById('composer-slash-completions');
        if (!list || list.children.length === 0) return;
        if (event.key === 'ArrowDown') {
            event.preventDefault();
            activeIndex = (activeIndex + 1) % list.children.length;
            renderCompletions(target);
        } else if (event.key === 'ArrowUp') {
            event.preventDefault();
            activeIndex = (activeIndex + list.children.length - 1) % list.children.length;
            renderCompletions(target);
        } else if (event.key === 'Escape') {
            event.preventDefault();
            clearCompletions();
        } else if (event.key === 'Tab') {
            event.preventDefault();
            const active = list.children[activeIndex] || list.children[0];
            if (active) {
                insertCommand(
                    target,
                    active.getAttribute('data-slash-insert') || '',
                    active.getAttribute('data-slash-takes-args') === 'true',
                );
            }
        }
    });

    document.addEventListener('click', (event) => {
        const target = event.target && event.target.closest
            ? event.target.closest('[data-slash-insert], #web-commands-list [data-slash-command]')
            : null;
        if (!target) return;
        const textarea = document.getElementById('composer-message');
        if (!textarea) return;
        const name =
            target.getAttribute('data-slash-insert') ||
            target.getAttribute('data-slash-command') ||
            '';
        if (!name) return;
        insertCommand(
            textarea,
            name,
            target.getAttribute('data-slash-takes-args') === 'true',
        );
    });
})();
";

#[cfg(test)]
pub const fn accessibility_css() -> &'static str {
    ACCESSIBILITY_CSS
}

/// Default loopback address for the local HTML/Actix renderer.
pub const DEFAULT_BIND_ADDRESS: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

/// Default viewport meta tag for responsive HTML rendering.
pub static VIEWPORT: LazyLock<String> =
    LazyLock::new(|| "width=device-width, initial-scale=1".to_string());

/// Build the guarded local browser launch URL for an HTML/Actix backend.
///
/// `access_token` is inserted unencoded. The URL opens `initial_session_id`, or without one the
/// most recently updated session.
#[must_use]
pub fn build_launch_url(
    address: std::net::SocketAddr,
    access_token: &str,
    initial_session_id: Option<bcode_session_models::SessionId>,
) -> String {
    use bcode_hyperchad_ui::context::PresentationContext as _;

    let target = initial_session_id.map_or_else(
        || format!("/?token={access_token}"),
        |session_id| {
            HtmlActixPresentationContext::new(access_token.into()).session_target(session_id)
        },
    );
    format!("http://{address}{target}")
}

/// Validate a requested HTML/Actix renderer bind address.
///
/// # Errors
///
/// Returns an error when a non-loopback address is requested without explicit opt-in.
pub const fn validate_bind_address(
    address: IpAddr,
    allow_non_loopback: bool,
) -> Result<IpAddr, &'static str> {
    if address.is_loopback() || allow_non_loopback {
        Ok(address)
    } else {
        Err("non-loopback web binds require explicit opt-in")
    }
}

fn with_browser_runtime(builder: AppBuilder) -> AppBuilder {
    let mut script = String::with_capacity(
        hyperchad::renderer_vanilla_js::SCRIPT.len() + COMPOSER_SLASH_COMPLETION_JS.len() + 1,
    );
    script.push_str(hyperchad::renderer_vanilla_js::SCRIPT);
    script.push('\n');
    script.push_str(COMPOSER_SLASH_COMPLETION_JS);
    builder
        .with_inline_css(ACCESSIBILITY_CSS)
        .with_static_asset_route(hyperchad::renderer::assets::StaticAssetRoute {
            route: format!(
                "js/{}",
                hyperchad::renderer_vanilla_js::SCRIPT_NAME_HASHED.as_str()
            ),
            target: hyperchad::renderer::assets::AssetPathTarget::FileContents(
                script.into_bytes().into(),
            ),
            not_found_behavior: None,
        })
}

/// Initialize the HTML/Actix application builder with a static initial snapshot.
///
/// Its [`router`] checks no access token.
#[must_use]
pub fn init_with_snapshot(
    snapshot: SessionViewSnapshot,
    sessions: Vec<SessionSummary>,
) -> AppBuilder {
    with_browser_runtime(
        AppBuilder::new()
            .with_actix_bind_address(DEFAULT_BIND_ADDRESS.to_string())
            .with_router(router(snapshot, sessions))
            .with_background(*BACKGROUND_COLOR)
            .with_title("bcode web".to_string())
            .with_description("HyperChad application for Bcode sessions".to_string())
            .with_viewport(VIEWPORT.clone())
            .with_size(1200.0, 800.0),
    )
}

/// Initialize the HTML/Actix application builder with a daemon-backed router.
///
/// # Errors
///
/// Returns an error when the state's client fails to ensure that a daemon is available
/// (see [`bcode_client::BcodeClient::ensure_daemon_available`]).
pub async fn init(state: &HyperChadAppState) -> Result<AppBuilder, ClientError> {
    state.client().ensure_daemon_available().await?;
    Ok(with_browser_runtime(
        AppBuilder::new()
            .with_actix_bind_address(DEFAULT_BIND_ADDRESS.to_string())
            .with_router(router_from_state(state.clone()))
            .with_background(*BACKGROUND_COLOR)
            .with_title("bcode web".to_string())
            .with_description("HyperChad application for Bcode sessions".to_string())
            .with_viewport(VIEWPORT.clone())
            .with_size(1200.0, 800.0),
    ))
}

/// Build the selected HTML/Actix application with an owned renderer runtime.
///
/// The returned runtime must remain alive until the application runner exits.
///
/// # Errors
///
/// Returns an error if the runtime or application fails to build.
pub fn build_app_with_runtime(
    builder: AppBuilder,
) -> Result<(App<DefaultRenderer>, switchy::unsync::runtime::Runtime), hyperchad::app::Error> {
    let runtime = switchy::unsync::runtime::Builder::new().build()?;
    let app = build_app(builder.with_runtime_handle(runtime.handle()))?;
    Ok((app, runtime))
}

/// Apply explicit trusted cross-origin read grants before starting the server.
///
/// Same-origin hosting requires no grants; application authorization is unchanged, so every
/// browser origin, even the listener's own, must also be listed in
/// [`HyperChadAppState::with_browser_origins`].
///
/// # Errors
/// Rejects malformed origins rather than granting wildcard CORS access.
pub fn configure_browser_origins(
    app: &mut App<DefaultRenderer>,
    origins: &[String],
) -> Result<(), &'static str> {
    let mut policy =
        hyperchad::renderer_html_actix::HttpPolicy::new(64 * 1024).with_sensitive_path_prefix("/");
    for origin in origins {
        policy = policy.with_cors_origin(origin.clone())?;
    }
    app.renderer.app.set_http_policy(policy);
    Ok(())
}

/// Build the selected HTML/Actix application from the provided builder.
///
/// # Errors
///
/// Returns an error if the application fails to build.
pub fn build_app(builder: AppBuilder) -> Result<App<DefaultRenderer>, hyperchad::app::Error> {
    use hyperchad::renderer::Renderer as _;

    let mut app = builder.build_default()?;
    // Launch URLs and semantic API responses carry session capabilities/content.
    // The upstream hook bounds streamed bodies before extraction and disables
    // built-in URL/body logging, not merely application-level JSON parsing.
    app.renderer.app.set_http_policy(
        hyperchad::renderer_html_actix::HttpPolicy::new(64 * 1024).with_sensitive_path_prefix("/"),
    );
    app.renderer.add_responsive_trigger(
        "narrow".to_owned(),
        hyperchad::renderer::transformer::ResponsiveTrigger::MaxWidth(
            hyperchad::renderer::transformer::Number::Integer(640),
        ),
    );
    app.renderer.add_responsive_trigger(
        "tablet".to_owned(),
        hyperchad::renderer::transformer::ResponsiveTrigger::MaxWidth(
            hyperchad::renderer::transformer::Number::Integer(960),
        ),
    );
    Ok(app)
}
