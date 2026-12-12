//! System-prompt sections contributed by enabled plugins.
//!
//! The host asks every provider of `bcode.prompt-contribution/v1` for sections, in plugin-id
//! order, telling it the session, agent profile, offered tools and working directory. A
//! provider that fails, times out or returns too many sections contributes nothing; a section
//! outside its bounds is dropped, never truncated; and contributions stop once the total budget
//! is used. The host adds no meaning of its own to the sections.

use std::time::Duration;

use bcode_plugin::PluginInvocationScope;
use bcode_plugin_sdk::ServiceCancellation;
use bcode_plugin_sdk::prompt_contribution::{
    INTERFACE_ID, MAX_SECTIONS, MAX_TOTAL_BYTES, OP_CONTRIBUTE, PromptContributionRequest,
    PromptContributionResponse, PromptSection,
};
use bcode_session_models::SessionId;

use crate::ServerState;

/// How long one contributor may take.
const CONTRIBUTOR_TIMEOUT: Duration = Duration::from_secs(2);

/// The contributed sections formatted for the system prompt, or `None` when there are none.
pub async fn collect(
    state: &ServerState,
    session_id: SessionId,
    agent_id: &str,
    mut offered_tools: Vec<String>,
) -> Option<String> {
    // A sorted set, so contributions come in plugin-id order.
    let providers = state
        .plugins
        .registry()
        .service_registry()
        .providers_for(INTERFACE_ID)
        .cloned()
        .unwrap_or_default();
    if providers.is_empty() {
        return None;
    }
    offered_tools.sort();
    offered_tools.dedup();
    let working_directory = state
        .sessions
        .session_working_directory(session_id)
        .await
        .ok()
        .map(|directory| directory.display().to_string());
    let request = PromptContributionRequest {
        session_id: session_id.to_string(),
        agent_id: Some(agent_id.to_owned()),
        offered_tools,
        working_directory,
    };
    let mut contributed = Vec::new();
    for provider in providers {
        let cancellation = ServiceCancellation::default();
        let response = state
            .plugins
            .invoke_service_json_scoped_cancellable::<_, PromptContributionResponse>(
                &provider,
                INTERFACE_ID,
                OP_CONTRIBUTE,
                &request,
                PluginInvocationScope::session(session_id.to_string()),
                CONTRIBUTOR_TIMEOUT,
                &cancellation,
            )
            .await;
        match response {
            Ok(response) => contributed.push(response.sections),
            Err(error) => {
                tracing::debug!(%provider, %error, "prompt contribution skipped");
            }
        }
    }
    format_sections(contributed)
}

/// Format contributions, keeping each contributor's sections in order and dropping what is out
/// of bounds.
fn format_sections(contributions: Vec<Vec<PromptSection>>) -> Option<String> {
    let mut text = String::new();
    for sections in contributions {
        if sections.len() > MAX_SECTIONS {
            continue;
        }
        for section in sections {
            if !section.is_within_bounds() {
                continue;
            }
            let block = format!("{}:\n{}", section.heading.trim(), section.text.trim());
            if text.len() + block.len() + 2 > MAX_TOTAL_BYTES {
                return (!text.is_empty()).then_some(text);
            }
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&block);
        }
    }
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bcode_plugin_sdk::{NativeServiceContext, RustPlugin, ServiceResponse};
    use std::collections::BTreeSet;
    use std::sync::Mutex;

    const GUIDE_MANIFEST: &str = "id='test.guide'\nname='Guide'\nversion='0.0.1'\n[[services]]\ninterface_id='bcode.prompt-contribution/v1'\nname='Guide'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";
    const ALPHA_MANIFEST: &str = "id='test.alpha'\nname='Alpha'\nversion='0.0.1'\n[[services]]\ninterface_id='bcode.prompt-contribution/v1'\nname='Alpha'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";
    const BROKEN_MANIFEST: &str = "id='test.broken-guide'\nname='Broken'\nversion='0.0.1'\n[[services]]\ninterface_id='bcode.prompt-contribution/v1'\nname='Broken'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";

    static SEEN: Mutex<Vec<PromptContributionRequest>> = Mutex::new(Vec::new());

    /// Contributes guidance only while `guide.tool` is offered.
    #[derive(Default)]
    struct Guide;
    impl RustPlugin for Guide {
        fn invoke_service(&mut self, context: NativeServiceContext) -> ServiceResponse {
            let request: PromptContributionRequest = context.request.payload_json().unwrap();
            SEEN.lock().unwrap().push(request.clone());
            let sections = if request.offers("guide.tool") {
                vec![PromptSection::new("Guide", "Use guide.tool.")]
            } else {
                Vec::new()
            };
            ServiceResponse::json(&PromptContributionResponse { sections }).unwrap()
        }
    }

    #[derive(Default)]
    struct Alpha;
    impl RustPlugin for Alpha {
        fn invoke_service(&mut self, _: NativeServiceContext) -> ServiceResponse {
            ServiceResponse::json(&PromptContributionResponse {
                sections: vec![PromptSection::new("Alpha", "First by plugin id.")],
            })
            .unwrap()
        }
    }

    #[derive(Default)]
    struct Broken;
    impl RustPlugin for Broken {
        fn invoke_service(&mut self, _: NativeServiceContext) -> ServiceResponse {
            ServiceResponse::error("unavailable", "broken contributor")
        }
    }

    macro_rules! fixture {
        ($manifest:expr, $plugin:ty) => {
            bcode_plugin::StaticBundledPlugin::from_definition($manifest, || {
                bcode_plugin_sdk::definition::rust_plugin_definition_from_manifest::<$plugin>(
                    $manifest,
                    <$plugin as RustPlugin>::component_registrations(),
                )
                .expect("fixture definition")
            })
        };
    }

    fn state(enabled: &[&str]) -> ServerState {
        let mut state = crate::tests::test_server_state(crate::SessionManager::default());
        state.plugins = crate::tests::load_test_plugins(
            &bcode_plugin::PluginSelection {
                mode: bcode_plugin::PluginSelectionMode::Explicit,
                enabled: enabled
                    .iter()
                    .map(|id| (*id).to_owned())
                    .collect::<BTreeSet<_>>(),
                disabled: BTreeSet::new(),
            },
            &[
                fixture!(GUIDE_MANIFEST, Guide),
                fixture!(ALPHA_MANIFEST, Alpha),
                fixture!(BROKEN_MANIFEST, Broken),
            ],
        )
        .unwrap();
        state
    }

    #[tokio::test]
    async fn enabled_contributors_are_asked_in_plugin_order_and_failures_are_skipped() {
        let state = state(&["test.guide", "test.alpha", "test.broken-guide"]);
        let session = SessionId::new();
        let tools = vec!["shell.run".to_owned(), "guide.tool".to_owned()];
        let guidance = collect(&state, session, "build", tools).await.unwrap();
        let seen = SEEN.lock().unwrap().last().cloned().unwrap();
        // Without the tool its guidance names, the contributor declines.
        let without = collect(&state, session, "build", vec!["shell.run".into()]).await;
        drop(state);
        assert_eq!(
            guidance,
            "Alpha:\nFirst by plugin id.\n\nGuide:\nUse guide.tool."
        );
        assert_eq!(seen.session_id, session.to_string());
        assert_eq!(seen.agent_id.as_deref(), Some("build"));
        assert_eq!(seen.offered_tools, ["guide.tool", "shell.run"]);
        assert_eq!(without.as_deref(), Some("Alpha:\nFirst by plugin id."));
    }

    #[tokio::test]
    async fn disabled_plugins_contribute_nothing() {
        let state = state(&["test.broken-guide"]);
        assert_eq!(
            collect(&state, SessionId::new(), "build", vec!["guide.tool".into()]).await,
            None
        );
        let none = state_without_contributors();
        assert_eq!(
            collect(&none, SessionId::new(), "build", Vec::new()).await,
            None
        );
    }

    fn state_without_contributors() -> ServerState {
        state(&[])
    }

    fn section(heading: &str, text: &str) -> PromptSection {
        PromptSection::new(heading, text)
    }

    #[test]
    fn sections_keep_their_order_and_drop_what_is_out_of_bounds() {
        let formatted = format_sections(vec![
            vec![section("First", "one"), section("", "dropped")],
            vec![section("Second", " two ")],
        ])
        .unwrap();
        assert_eq!(formatted, "First:\none\n\nSecond:\ntwo");
        assert_eq!(format_sections(vec![Vec::new()]), None);
    }

    #[test]
    fn a_contributor_with_too_many_sections_contributes_nothing() {
        let many = (0..=MAX_SECTIONS)
            .map(|index| section(&format!("S{index}"), "x"))
            .collect();
        assert_eq!(format_sections(vec![many]), None);
    }

    #[test]
    fn contributions_stop_at_the_total_budget() {
        let big = "x".repeat(2000);
        let contributions = (0..8)
            .map(|index| vec![section(&format!("S{index}"), &big)])
            .collect();
        let formatted = format_sections(contributions).unwrap();
        assert!(formatted.len() <= MAX_TOTAL_BYTES);
        assert!(formatted.starts_with("S0:"));
    }
}
