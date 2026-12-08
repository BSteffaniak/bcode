//! `[page]`: agent-authored HTML pages (inline `page` fences, page tools, browser view).

use hyperchad_docs_config_derive::{ConfigDoc, ConfigDocEnum};
use serde::{Deserialize, Serialize};

/// Whether page scripts may run (a global default and opt-out).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum PageScriptMode {
    /// Pages may run scripts, in the terminal and in the browser view.
    #[default]
    On,
    /// No page runs scripts, whatever its own policy says.
    Off,
}

/// Page network access.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum PageNetworkMode {
    /// Pages load nothing from the network.
    #[default]
    Deny,
    /// Pages may load from `network_hosts` (every host when the list is empty).
    Allow,
}

/// How pages open in a browser.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum PageBrowserMode {
    /// Served on a per-page localhost origin with a strict content security policy, updated
    /// live when the page changes.
    #[default]
    Server,
    /// Exported as a self-contained `.html` file and opened from disk.
    File,
}

/// Where a page opens when nothing else is chosen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDocEnum)]
#[serde(rename_all = "snake_case")]
pub enum PageOpenMode {
    /// Inline in the transcript.
    #[default]
    Inline,
    /// In a panel over the transcript.
    Panel,
    /// In a browser (see `browser`).
    Browser,
    /// As an exported file.
    File,
}

/// Resource bounds of page rendering. They bound work and memory; they are not content caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "page.limits")]
#[serde(default, deny_unknown_fields)]
pub struct PageLimitsConfig {
    /// Memory bound of one page's script runtime in the terminal, in MiB.
    pub memory_mb: u32,
    /// CPU time one script turn of a page may use (one script, timer, animation frame or
    /// event's listeners), in milliseconds.
    pub cpu_ms_per_tick: u32,
    /// Most pixels one rasterized image island is drawn with; larger islands scale down.
    pub island_max_px: u64,
    /// Largest library (a fetched script or stylesheet) a page uses, in MiB, at most 16.
    /// Pages share one stored copy of a library and the terminal loads it once.
    pub library_mb: u32,
}

impl Default for PageLimitsConfig {
    fn default() -> Self {
        Self {
            memory_mb: 256,
            cpu_ms_per_tick: 10_000,
            island_max_px: 4_194_304,
            library_mb: 12,
        }
    }
}

/// External resources fetched into pages (`[page.sources]`).
///
/// Scripts, stylesheets, images and media a page references by absolute URL are fetched into
/// it when an agent writes it. Entries are hosts (`cdn.jsdelivr.net`,
/// `*.example.com` for subdomains) or exact URLs; an exact URL outranks a host, and at the
/// same rank `deny` outranks `ask`, which outranks `allow`. Unlisted URLs are asked about.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "page.sources")]
#[serde(default, deny_unknown_fields)]
pub struct PageSourcesConfig {
    /// Fetched without asking.
    pub allow: Vec<String>,
    /// Fetched after the user approves (the tool approval lists each URL).
    pub ask: Vec<String>,
    /// Never fetched; the tool result reports them.
    pub deny: Vec<String>,
}

/// Agent-authored HTML pages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ConfigDoc)]
#[config_doc(section = "page")]
#[serde(default, deny_unknown_fields)]
pub struct PageConfig {
    /// Render `page` fences and page tool results as laid-out pages in the terminal; when
    /// off they show their fallback text.
    pub inline: bool,
    /// Whether page scripts may run (`on` or `off`).
    pub js: PageScriptMode,
    /// Page network access (`deny` or `allow`).
    pub network: PageNetworkMode,
    /// Hosts pages may load from when `network = "allow"`; empty allows every host.
    pub network_hosts: Vec<String>,
    /// How pages open in a browser (`server` or `file`).
    pub browser: PageBrowserMode,
    /// Where pages open by default (`inline`, `panel`, `browser` or `file`).
    pub open_default: PageOpenMode,
    /// External resources fetched into pages when they are written, and subresources of
    /// pages opened with `bcode open`.
    #[config_doc(nested)]
    pub sources: PageSourcesConfig,
    /// Whether a page opened from a URL with `bcode open` may request its own origin at
    /// runtime (`fetch()`, `XMLHttpRequest`). Never applies to pages agents write.
    pub open_origin_fetch: bool,
    /// Resource bounds.
    #[config_doc(nested)]
    pub limits: PageLimitsConfig,
}

impl Default for PageConfig {
    fn default() -> Self {
        Self {
            inline: true,
            js: PageScriptMode::default(),
            network: PageNetworkMode::default(),
            network_hosts: Vec::new(),
            browser: PageBrowserMode::default(),
            open_default: PageOpenMode::default(),
            sources: PageSourcesConfig::default(),
            open_origin_fetch: true,
            limits: PageLimitsConfig::default(),
        }
    }
}

impl PageConfig {
    /// The default policy of pages that name none (inline `page` fences).
    #[must_use]
    pub fn default_policy(&self) -> bcode_page_models::PagePolicy {
        self.cap(&bcode_page_models::PagePolicy {
            open: match self.open_default {
                PageOpenMode::Inline => bcode_page_models::PageOpen::Inline,
                PageOpenMode::Panel => bcode_page_models::PageOpen::Panel,
                PageOpenMode::Browser => bcode_page_models::PageOpen::Browser,
                PageOpenMode::File => bcode_page_models::PageOpen::File,
            },
            network: bcode_page_models::NetworkPolicy::Allow {
                hosts: std::collections::BTreeSet::new(),
            },
            ..bcode_page_models::PagePolicy::default()
        })
    }

    /// `policy` narrowed by this configuration: scripts off when configured off, network
    /// denied when configured denied, and allowed hosts limited to the configured hosts.
    #[must_use]
    pub fn cap(&self, policy: &bcode_page_models::PagePolicy) -> bcode_page_models::PagePolicy {
        use bcode_page_models::{NetworkPolicy, ScriptPolicy};
        let mut capped = policy.clone();
        if self.js == PageScriptMode::Off {
            capped.js = ScriptPolicy::Off;
        }
        capped.network = match (self.network, &policy.network) {
            (PageNetworkMode::Deny, _) | (_, NetworkPolicy::Deny) => NetworkPolicy::Deny,
            (PageNetworkMode::Allow, NetworkPolicy::Allow { hosts }) => {
                let configured: std::collections::BTreeSet<String> =
                    self.network_hosts.iter().cloned().collect();
                let restricted = !configured.is_empty();
                let hosts = match (restricted, hosts.is_empty()) {
                    (false, _) => hosts.clone(),
                    (true, true) => configured,
                    (true, false) => hosts.intersection(&configured).cloned().collect(),
                };
                if restricted && hosts.is_empty() {
                    NetworkPolicy::Deny
                } else {
                    NetworkPolicy::Allow { hosts }
                }
            }
        };
        capped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_page_models::{NetworkPolicy, PagePolicy, ScriptPolicy};
    use std::collections::BTreeSet;

    #[test]
    fn defaults_deny_network_and_allow_scripts() {
        let config: PageConfig = toml::from_str("").unwrap();
        assert_eq!(config, PageConfig::default());
        let policy = config.default_policy();
        assert_eq!(policy.js, ScriptPolicy::On);
        assert_eq!(policy.network, NetworkPolicy::Deny);
    }

    #[test]
    fn configuration_narrows_page_policies() {
        let config: PageConfig = toml::from_str(
            "js = \"off\"\nnetwork = \"allow\"\nnetwork_hosts = [\"cdn.example\"]\nbrowser = \"file\"\nopen_default = \"panel\"\nsources = { allow = [\"cdn.jsdelivr.net\"], deny = [\"unpkg.com\"] }\n[limits]\nisland_max_px = 1000\n",
        )
        .unwrap();
        assert_eq!(config.browser, PageBrowserMode::File);
        assert_eq!(config.limits.island_max_px, 1000);
        assert_eq!(config.sources.allow, ["cdn.jsdelivr.net"]);
        assert_eq!(config.sources.deny, ["unpkg.com"]);
        assert_eq!(config.sources.ask, Vec::<String>::new());
        let page = PagePolicy {
            network: NetworkPolicy::Allow {
                hosts: BTreeSet::from(["cdn.example".to_owned(), "evil.example".to_owned()]),
            },
            ..PagePolicy::default()
        };
        let capped = config.cap(&page);
        assert_eq!(capped.js, ScriptPolicy::Off);
        assert_eq!(
            capped.network,
            NetworkPolicy::Allow {
                hosts: BTreeSet::from(["cdn.example".to_owned()])
            }
        );
        assert!(toml::from_str::<PageConfig>("unknown = 1").is_err());
    }
}
