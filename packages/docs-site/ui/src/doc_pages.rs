//! Central registry of documentation pages.

use std::sync::LazyLock;

use hyperchad_docs_site::link_map::resolve_href;
use hyperchad_docs_site::{
    DocPage, DocsSection, PageKind, docs_generated_page, docs_markdown_page,
};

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

fn generate_cli() -> String {
    docs::generate_cli_reference()
}

fn generate_config() -> String {
    docs::generate_config_reference()
}

/// Where links lead whose target has no page on the site.
const REPOSITORY: &str = "https://github.com/BSteffaniak/bcode/blob/master";

/// Every doc page served by the site, in sidebar display order within each
/// section.
///
/// Relative links to files that have no page lead to the repository.
pub static DOC_PAGES: LazyLock<Vec<DocPage>> = LazyLock::new(|| {
    let mut pages = REGISTERED.to_vec();
    for page in &mut pages {
        if let (Some(source), PageKind::Markdown { contents }) = (page.source, &mut page.kind) {
            *contents = Box::leak(link_to_repository(contents, source).into_boxed_str());
        }
    }
    pages
});

/// Replace the relative link targets in `markdown` that no page of the site has.
fn link_to_repository(markdown: &str, source: &str) -> String {
    let mut linked = String::with_capacity(markdown.len());
    let mut in_code = false;
    for line in markdown.split_inclusive('\n') {
        in_code ^= line.trim_start().starts_with("```");
        let mut rest = line;
        while !in_code && let Some((before, target, after)) = next_link(rest) {
            linked.push_str(before);
            if is_relative(target) && resolve_href(target, source, REGISTERED).is_none() {
                linked.push_str(REPOSITORY);
                linked.push('/');
                linked.push_str(&repository_path(target, source));
            } else {
                linked.push_str(target);
            }
            rest = after;
        }
        linked.push_str(rest);
    }
    linked
}

/// Split `text` around the target of its first inline link.
fn next_link(text: &str) -> Option<(&str, &str, &str)> {
    let start = text.find("](")? + 2;
    let end = start + text[start..].find(')')?;
    Some((&text[..start], &text[start..end], &text[end..]))
}

fn is_relative(target: &str) -> bool {
    !target.contains(':') && !target.starts_with(['#', '/'])
}

/// Where `target`, relative to the file `source`, is in the repository.
fn repository_path(target: &str, source: &str) -> String {
    let mut parts: Vec<_> = source.split('/').collect();
    parts.pop();
    for part in target.split('/') {
        match part {
            "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

static REGISTERED: &[DocPage] = &[
    docs_markdown_page! {
        source: "docs/getting-started.md",
        route: "/docs",
        title: None,
        section: GETTING_STARTED,
        nav_label: "Getting Started",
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
    use bcode_config::{
        BCODE_CONFIG_TOML_ENV, BcodeConfig, ConfigDocSchema, ConfigEnvironment, FieldDoc,
        NestedFieldDoc,
    };
    use std::collections::HashSet;
    use std::ffi::OsString;
    use std::path::PathBuf;
    use toml::Value;

    #[test]
    fn routes_are_unique() {
        let mut seen = HashSet::new();
        for page in DOC_PAGES.iter() {
            assert!(seen.insert(page.route), "duplicate route: {}", page.route);
        }
    }

    #[test]
    fn relative_links_lead_to_a_page_or_to_a_file_of_the_repository() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let mut in_repository = 0;
        for page in DOC_PAGES.iter() {
            let Some(source) = page.source else { continue };
            let markdown = page_markdown(page).expect("markdown");
            let mut rest = markdown.as_str();
            while let Some((_, target, after)) = next_link(rest) {
                rest = after;
                if let Some(path) = target.strip_prefix(REPOSITORY) {
                    let path = path.split('#').next().expect("path");
                    assert!(
                        root.join(&path[1..]).exists(),
                        "{source}: {target} is not in the repository"
                    );
                    in_repository += 1;
                } else {
                    assert!(
                        !is_relative(target) || resolve_href(target, source, &DOC_PAGES).is_some(),
                        "{source}: {target} leads nowhere on the site"
                    );
                }
            }
        }
        assert!(in_repository > 0);
    }

    #[test]
    fn links_in_code_stay_as_they_are() {
        let markdown =
            "[a](skills.md#x) [b](../README.md) [c](#d)\n```md\n[e](f.md)\n```\n[g](h.md)";
        assert_eq!(
            link_to_repository(markdown, "docs/sdk.md"),
            format!(
                "[a](skills.md#x) [b]({REPOSITORY}/README.md) [c](#d)\n```md\n[e](f.md)\n```\n\
                 [g]({REPOSITORY}/docs/h.md)"
            )
        );
    }

    #[test]
    fn nav_pages_have_labels() {
        for page in DOC_PAGES.iter() {
            assert!(
                page.nav_label.is_some(),
                "missing nav label: {}",
                page.route
            );
        }
    }

    #[test]
    fn docs_pages_have_non_empty_content() {
        for page in DOC_PAGES.iter() {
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

    fn page_markdown(page: &DocPage) -> Option<String> {
        match page.kind {
            PageKind::Markdown { contents } => Some(contents.to_owned()),
            PageKind::GeneratedMarkdown { generate } => Some(generate()),
            PageKind::Custom { .. } => None,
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
        for page in DOC_PAGES.iter() {
            let Some(contents) = page_markdown(page) else {
                continue;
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

    /// Add the keys of `value` that `fields` do not document to `unknown`.
    fn collect_unknown_keys(
        path: &str,
        value: &Value,
        fields: &[FieldDoc],
        unknown: &mut Vec<String>,
    ) {
        let Some(table) = value.as_table() else {
            return;
        };
        // A section that is itself a map has a single field without a name.
        if let [field] = fields
            && field.toml_key.is_empty()
        {
            collect_unknown_in_field(path, value, field, unknown);
            return;
        }
        for (key, value) in table {
            let path = format!("{path}.{key}");
            match fields.iter().find(|field| field.toml_key == key) {
                Some(field) => collect_unknown_in_field(&path, value, field, unknown),
                None => unknown.push(path),
            }
        }
    }

    fn collect_unknown_in_field(
        path: &str,
        value: &Value,
        field: &FieldDoc,
        unknown: &mut Vec<String>,
    ) {
        match &field.nested {
            Some(NestedFieldDoc::Inline { fields, .. }) => {
                collect_unknown_keys(path, value, fields, unknown);
            }
            Some(NestedFieldDoc::Map { value_fields, .. }) => {
                for (key, value) in value.as_table().into_iter().flatten() {
                    collect_unknown_keys(&format!("{path}.{key}"), value, value_fields, unknown);
                }
            }
            Some(NestedFieldDoc::List { item_fields, .. }) => {
                for item in value.as_array().into_iter().flatten() {
                    collect_unknown_keys(path, item, item_fields, unknown);
                }
            }
            Some(NestedFieldDoc::MapValue { .. } | NestedFieldDoc::ListValue { .. }) | None => {}
        }
    }

    fn unknown_config_keys(example: &str) -> Vec<String> {
        let value: Value = toml::from_str(example).expect("example is TOML");
        let mut unknown = Vec::new();
        collect_unknown_keys("", &value, &BcodeConfig::field_docs(), &mut unknown);
        unknown
    }

    #[test]
    fn unknown_config_keys_are_found_at_every_depth() {
        assert_eq!(
            unknown_config_keys(
                "[auth]\nactive_profile = \"x\"\n[auth.profiles.x]\napi_key_env = \"X\"\n\
                 [agent.plan.permissions]\nread = \"allow\"\n"
            ),
            [
                ".agent.plan.permissions",
                ".auth.active_profile",
                ".auth.profiles.x.api_key_env"
            ]
        );
    }

    /// The only configuration sources of an example; the computer's own are not read.
    struct ExampleEnvironment(&'static str, String);

    impl ConfigEnvironment for ExampleEnvironment {
        fn var(&self, name: &str) -> Option<String> {
            match name {
                "HOME" => Some("/nonexistent/bcode-docs-home".to_owned()),
                _ => (name == self.0).then(|| self.1.clone()),
            }
        }

        fn var_os(&self, name: &str) -> Option<OsString> {
            self.var(name).map(OsString::from)
        }

        fn current_dir(&self) -> PathBuf {
            "/nonexistent/bcode-docs-workspace".into()
        }
    }

    /// The problems that the git UI finds with configuration from the variable `name`.
    fn git_ui_problems(name: &'static str, example: &str) -> Vec<String> {
        let environment = ExampleEnvironment(name, example.to_owned());
        let options = bcode_git_ui::config::ConfigOptions::default();
        bcode_git_ui::config::load_in(&environment.current_dir(), &options, &environment)
            .diagnostics
    }

    /// The problems that Bcode finds with an example for `bcode.toml`.
    fn bcode_config_problems(example: &str) -> Vec<String> {
        let mut problems = unknown_config_keys(example)
            .into_iter()
            .map(|key| format!("unknown key {key}"))
            .collect::<Vec<_>>();
        let environment = ExampleEnvironment(BCODE_CONFIG_TOML_ENV, example.to_owned());
        if let Err(error) = bcode_config::load_config_with_environment(&environment) {
            problems.push(error.to_string());
        }
        // The section that the Git plugin owns is opaque to the schema of `bcode.toml`.
        problems.extend(git_ui_problems(BCODE_CONFIG_TOML_ENV, example));
        problems
    }

    /// The problems with a part of a plugin manifest.
    fn manifest_problems(example: &str) -> Vec<String> {
        let example = format!(
            "id = \"x\"\nname = \"x\"\nversion = \"1.0.0\"\n\
             runtime = {{ type = \"native\", abi_version = 1, library = \"x\" }}\n{example}"
        );
        let manifest = match toml::from_str::<bcode_plugin::PluginManifest>(&example) {
            Ok(manifest) => manifest,
            Err(error) => return vec![error.to_string()],
        };
        // A manifest ignores unknown keys, so they are missing when it is written again.
        let written = Value::try_from(manifest).expect("manifest serializes");
        let written = &written["services"];
        let example: Value = toml::from_str(&example).expect("example is TOML");
        let services = example["services"].as_array().expect("services");
        services
            .iter()
            .enumerate()
            .flat_map(|(index, service)| {
                service
                    .as_table()
                    .expect("service")
                    .keys()
                    .filter(move |key| written[index].get(key.as_str()).is_none())
                    .map(|key| format!("unknown key services.{key}"))
            })
            .collect()
    }

    /// Whether every entry declares a Cargo dependency or a table of them.
    fn is_cargo_manifest(example: &toml::Table) -> bool {
        example.iter().all(|(key, value)| {
            matches!(key.as_str(), "dependencies" | "dev-dependencies")
                || value.get("path").is_some() && value.get("default-features").is_some()
        })
    }

    fn toml_example_problems(route: &str, example: &str) -> Vec<String> {
        let table = match toml::from_str::<toml::Table>(example) {
            Ok(table) => table,
            Err(error) => return vec![error.to_string()],
        };
        if is_cargo_manifest(&table) {
            return Vec::new();
        }
        if table.keys().eq(["services"]) {
            return manifest_problems(example);
        }
        if route == "/docs/git-ui" && !table.contains_key("plugins") {
            return git_ui_problems(bcode_git_ui::config::GIT_CONFIG_TOML_ENV, example);
        }
        // A command rule on its own is shown without the section it belongs to.
        if table.values().all(Value::is_str) && table.keys().all(|key| key.contains(' ')) {
            let section = "[agent.build.permission.command_patterns]";
            return bcode_config_problems(&format!("{section}\n{example}"));
        }
        bcode_config_problems(example)
    }

    #[test]
    fn toml_examples_are_accepted_by_the_real_configuration() {
        let mut checked = 0;
        let mut rejected = Vec::new();
        for page in DOC_PAGES.iter() {
            let Some(contents) = page_markdown(page) else {
                continue;
            };
            for example in code_blocks(&contents, &["toml"]) {
                checked += 1;
                let problems = toml_example_problems(page.route, &example);
                if !problems.is_empty() {
                    rejected.push(format!("{}:\n{example}{}", page.route, problems.join("\n")));
                }
            }
        }
        assert!(checked > 50, "only {checked} examples were found");
        assert!(rejected.is_empty(), "{}", rejected.join("\n\n"));
    }

    #[test]
    fn wrong_toml_examples_are_rejected() {
        for (route, example) in [
            (
                "/docs/config",
                "[agent.build.tools.shell]\nexecute = \"ask\"",
            ),
            ("/docs/config", "[auth]\nactive_profile = \"openai\""),
            ("/docs/config", "[client]\nrequest_timeout_secs = 0"),
            ("/docs/config", "[unknown]\nkey = 1"),
            (
                "/docs/git-ui",
                "[plugins.config.\"bcode.git\".ui]\nunknown = 1",
            ),
            ("/docs/git-ui", "unknown = 1"),
            (
                "/docs/plugins",
                "[[services]]\ninterface_id = \"x/v1\"\nunknown = 1",
            ),
            ("/docs/permissions", "\"git [unclosed\" = \"perhaps\""),
        ] {
            assert!(
                !toml_example_problems(route, example).is_empty(),
                "{example}"
            );
        }
    }

    #[test]
    fn markdown_page_sources_are_workspace_docs() {
        for page in DOC_PAGES.iter() {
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
