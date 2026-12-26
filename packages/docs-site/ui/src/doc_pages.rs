//! Central registry of documentation pages.

use hyperchad_docs_site::{DocPage, DocsSection, docs_generated_page, docs_markdown_page};

use crate::pages::docs;

const GETTING_STARTED: &str = "getting-started";
const REFERENCE: &str = "reference";
const CAPABILITIES: &str = "capabilities";
const OPERATIONS: &str = "operations";
const DEVELOPMENT: &str = "development";

/// Sidebar sections, in display order.
pub static DOC_SECTIONS: &[DocsSection] = &[
    DocsSection::new(GETTING_STARTED, "Getting Started"),
    DocsSection::new(REFERENCE, "Reference"),
    DocsSection::new(CAPABILITIES, "Capabilities"),
    DocsSection::new(OPERATIONS, "Operations"),
    DocsSection::new(DEVELOPMENT, "Development"),
];

fn generate_getting_started() -> String {
    include_str!("../../../../docs/getting-started.md").to_string()
}

fn generate_cli() -> String {
    docs::generate_cli_reference()
}

fn generate_config() -> String {
    docs::generate_config_reference()
}

/// Every doc page served by the site, in sidebar display order within each
/// section.
pub static DOC_PAGES: &[DocPage] = &[
    docs_generated_page! {
        route: "/docs",
        title: None,
        section: GETTING_STARTED,
        nav_label: "Getting Started",
        generate: generate_getting_started,
    },
    docs_markdown_page! {
        source: "docs/sdk.md",
        route: "/docs/sdk",
        title: "Rust SDK",
        section: GETTING_STARTED,
        nav_label: "Rust SDK",
    },
    docs_markdown_page! {
        source: "docs/tui-keybindings.md",
        route: "/docs/tui-keybindings",
        title: "TUI Keybindings",
        section: GETTING_STARTED,
        nav_label: "TUI Keybindings",
    },
    docs_markdown_page! {
        source: "docs/plugins.md",
        route: "/docs/plugins",
        title: "Plugins",
        section: GETTING_STARTED,
        nav_label: "Plugins",
    },
    docs_generated_page! {
        route: "/docs/cli",
        title: "CLI Reference",
        section: REFERENCE,
        nav_label: "CLI",
        generate: generate_cli,
    },
    docs_generated_page! {
        route: "/docs/config",
        title: "Configuration Reference",
        section: REFERENCE,
        nav_label: "Config",
        generate: generate_config,
    },
    docs_markdown_page! {
        source: "docs/skills.md",
        route: "/docs/skills",
        title: "Skills",
        section: CAPABILITIES,
        nav_label: "Skills",
    },
    docs_markdown_page! {
        source: "docs/worktrees.md",
        route: "/docs/worktrees",
        title: "Worktrees",
        section: CAPABILITIES,
        nav_label: "Worktrees",
    },
    docs_markdown_page! {
        source: "docs/git-ui.md",
        route: "/docs/git-ui",
        title: "Git client",
        section: CAPABILITIES,
        nav_label: "Git client",
    },
    docs_markdown_page! {
        source: "docs/permissions.md",
        route: "/docs/permissions",
        title: "Permissions",
        section: CAPABILITIES,
        nav_label: "Permissions",
    },
    docs_markdown_page! {
        source: "docs/reasoning-presentation.md",
        route: "/docs/reasoning-presentation",
        title: "Reasoning Presentation",
        section: CAPABILITIES,
        nav_label: "Reasoning Presentation",
    },
    docs_markdown_page! {
        source: "docs/session-import-plugins.md",
        route: "/docs/session-import-plugins",
        title: "Session Import Plugins",
        section: CAPABILITIES,
        nav_label: "Session Imports",
    },
    docs_markdown_page! {
        source: "docs/openai-subscription-failover.md",
        route: "/docs/openai-subscription-failover",
        title: "OpenAI Subscription Failover",
        section: OPERATIONS,
        nav_label: "OpenAI Failover",
    },
    docs_markdown_page! {
        source: "docs/release-builds.md",
        route: "/docs/release-builds",
        title: "Release Builds",
        section: OPERATIONS,
        nav_label: "Release Builds",
    },
    docs_markdown_page! {
        source: "docs/session-persistence-architecture.md",
        route: "/docs/session-persistence-architecture",
        title: "Session Persistence Architecture",
        section: DEVELOPMENT,
        nav_label: "Session Persistence",
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use hyperchad_docs_site::PageKind;
    use std::collections::HashSet;

    #[test]
    fn routes_are_unique() {
        let mut seen = HashSet::new();
        for page in DOC_PAGES {
            assert!(seen.insert(page.route), "duplicate route: {}", page.route);
        }
    }

    #[test]
    fn nav_pages_have_labels() {
        for page in DOC_PAGES {
            assert!(
                page.nav_label.is_some(),
                "missing nav label: {}",
                page.route
            );
        }
    }

    #[test]
    fn docs_pages_have_non_empty_content() {
        for page in DOC_PAGES {
            match page.kind {
                PageKind::Markdown { contents } => assert!(
                    !contents.trim().is_empty(),
                    "markdown page is empty: {}",
                    page.route
                ),
                PageKind::GeneratedMarkdown { generate } => {
                    let contents = generate();
                    assert!(
                        !contents.trim().is_empty(),
                        "generated page is empty: {}",
                        page.route
                    );
                }
                PageKind::Custom { .. } => {}
            }
        }
    }

    /// The fenced code blocks of `page` in one of `languages`.
    fn code_blocks(page: &str, languages: &[&str]) -> Vec<String> {
        let mut blocks = Vec::new();
        let mut current: Option<(bool, String)> = None;
        for line in page.lines() {
            if let Some(info) = line.trim_start().strip_prefix("```") {
                match current.take() {
                    None => current = Some((languages.contains(&info.trim()), String::new())),
                    Some((true, block)) => blocks.push(block),
                    Some((false, _)) => {}
                }
            } else if let Some((_, block)) = &mut current {
                block.push_str(line.trim_start());
                block.push('\n');
            }
        }
        blocks
    }

    /// The words of a simple shell command, without its comment.
    fn shell_words(line: &str) -> Vec<String> {
        let mut words = Vec::new();
        let mut word: Option<String> = None;
        let mut quote = None;
        for character in line.chars() {
            match (quote, character) {
                (Some(open), close) if open == close => quote = None,
                (None, '\'' | '"') => {
                    quote = Some(character);
                    word.get_or_insert_default();
                }
                (None, '#') if word.is_none() => break,
                (None, space) if space.is_whitespace() => words.extend(word.take()),
                _ => word.get_or_insert_default().push(character),
            }
        }
        words.extend(word);
        words
    }

    /// Replace a placeholder such as `<session-id>` or `SESSION_ID` with a value for it.
    fn fill_placeholder(word: &str) -> String {
        match word {
            "<session-id>" | "SESSION_ID" => "8a681342-579e-4d00-a93f-3d35da81b8d1".to_owned(),
            _ => word.replace(['<', '>'], ""),
        }
    }

    /// Every `bcode` command in the shell blocks of the site, parsed with the commands of the
    /// root and of the plugins that the dev-dependency `bcode_bundled_plugins` enables, some of which
    /// replace a command of the root. A page that shows a command of another plugin needs its feature
    /// there.
    #[tokio::test]
    async fn cli_examples_are_accepted_by_the_real_parser() {
        let parser = bcode_cli::selected_root_command(
            &bcode_config::BcodeConfig::default(),
            &bcode_bundled_plugins::static_bundled_plugins(),
            &[],
        )
        .await
        .expect("bundled plugin commands compose");
        let mut checked = 0;
        let mut rejected = Vec::new();
        for page in DOC_PAGES {
            let contents = match page.kind {
                PageKind::Markdown { contents } => contents.to_owned(),
                PageKind::GeneratedMarkdown { generate } => generate(),
                PageKind::Custom { .. } => continue,
            };
            for block in code_blocks(&contents, &["sh", "bash", "text"]) {
                for line in block.replace("\\\n", " ").lines() {
                    // An optional part, as in `[--method <method>]`, is given.
                    let line = line.replace(" [", " ").replace(']', "");
                    let words = shell_words(&line);
                    if words.first().is_none_or(|program| program != "bcode") {
                        continue;
                    }
                    checked += 1;
                    let words = words.iter().map(|word| fill_placeholder(word));
                    if let Err(error) = parser.clone().try_get_matches_from(words) {
                        rejected.push(format!("{}: {line}\n{error}", page.route));
                    }
                }
            }
        }
        assert!(checked > 40, "only {checked} examples were found");
        assert!(rejected.is_empty(), "{}", rejected.join("\n"));
    }

    #[test]
    fn markdown_page_sources_are_workspace_docs() {
        for page in DOC_PAGES {
            if let Some(source) = page.source {
                assert!(
                    source.starts_with("docs/"),
                    "unexpected source for {}: {source}",
                    page.route
                );
            }
        }
    }
}
