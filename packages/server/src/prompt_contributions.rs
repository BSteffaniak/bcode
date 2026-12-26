//! System-prompt sections contributed by enabled plugins.
//!
//! The host asks every provider of `prompt-contribution/v1` for sections, in plugin-id
//! order, telling it the session, agent profile, offered tools, working directory, who reads the
//! replies and which managed harness (if any) runs the session. A harness process opened for a
//! parent session's tool call answers that parent agent. Otherwise the audience comes only from the
//! session's canonical creation: a child the host created through delegation answers its parent
//! agent; every other session, including ordinary children people open directly, answers a
//! person. A
//! provider that fails, times out or returns too many sections contributes nothing; a section
//! outside its bounds is dropped, never truncated; and contributions stop once the total budget
//! is used. The host adds no meaning of its own to the sections.

use std::time::Duration;

use bcode_plugin::PluginInvocationScope;
use bcode_plugin_sdk::ServiceCancellation;
use bcode_plugin_sdk::prompt_contribution::{
    MAX_SECTIONS, MAX_TOTAL_BYTES, PromptAudience, PromptContributionRequest, PromptSection,
    contract,
};
use bcode_session_models::SessionId;

use crate::ServerState;

/// The managed harness process a contribution is for.
#[derive(Debug, Clone, Copy)]
pub struct HarnessScope<'a> {
    /// The harness instance, such as `claude-code`.
    pub instance_id: &'a str,
    /// Whether the host admitted this process's Open for a parent session's tool call (a
    /// harness delegation or continuation), so its replies go to that parent's model.
    pub opened_by_parent_tool: bool,
}

/// How long one contributor may take.
const CONTRIBUTOR_TIMEOUT: Duration = Duration::from_secs(2);

/// The contributed sections formatted for the system prompt, or `None` when there are none.
///
/// `harness` describes the managed harness process being opened, or is `None` for Bcode's own
/// model loop; `offered_tools` are then the Bcode tools bridged into that harness.
pub async fn collect(
    state: &ServerState,
    session_id: SessionId,
    agent_id: &str,
    mut offered_tools: Vec<String>,
    harness: Option<HarnessScope<'_>>,
) -> Option<String> {
    // A sorted set, so contributions come in plugin-id order.
    let providers = state
        .plugins
        .registry()
        .service_registry()
        .providers_for(contract::INTERFACE_ID_STR)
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
        audience: if harness.is_some_and(|harness| harness.opened_by_parent_tool) {
            PromptAudience::ParentAgent
        } else {
            Box::pin(audience(state, session_id)).await
        },
        harness_instance: harness.map(|harness| harness.instance_id.to_owned()),
    };
    let mut contributed = Vec::new();
    for provider in providers {
        let cancellation = ServiceCancellation::default();
        let response = state
            .plugins
            .invoke_endpoint_scoped_cancellable::<contract::client::ContributeEndpoint>(
                &provider,
                &contract::client::ContributeRequest {
                    request: request.clone(),
                },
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

/// Who reads `session_id`'s replies: its parent agent when the host created it through
/// delegation, otherwise a person. Reads one creation event. A session whose creation cannot be
/// read is treated as answering a person, which only adds guidance; it grants nothing.
pub async fn audience(state: &ServerState, session_id: SessionId) -> PromptAudience {
    match crate::session_spawning::retained_spawn(state, session_id).await {
        Ok(Some(spawn)) if spawn.delegation.is_some() => PromptAudience::ParentAgent,
        _ => PromptAudience::User,
    }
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
    use bcode_plugin_sdk::prompt_contribution::{PromptContributionResponse, bpdl, contract};
    use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
    use std::collections::BTreeSet;
    use std::future::Future;
    use std::sync::Mutex;

    const GUIDE_MANIFEST: &str = "id='test.guide'\nname='Guide'\nversion='0.0.1'\n[[services]]\ninterface_id='prompt-contribution/v1'\nname='Guide'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";
    const ALPHA_MANIFEST: &str = "id='test.alpha'\nname='Alpha'\nversion='0.0.1'\n[[services]]\ninterface_id='prompt-contribution/v1'\nname='Alpha'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";
    const BROKEN_MANIFEST: &str = "id='test.broken-guide'\nname='Broken'\nversion='0.0.1'\n[[services]]\ninterface_id='prompt-contribution/v1'\nname='Broken'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";

    static SEEN: Mutex<Vec<PromptContributionRequest>> = Mutex::new(Vec::new());

    /// Contributes guidance only while `guide.tool` is offered.
    fn guide(request: &PromptContributionRequest) -> Vec<PromptSection> {
        SEEN.lock().unwrap().push(request.clone());
        if request.offers("guide.tool") {
            vec![PromptSection::new("Guide", "Use guide.tool.")]
        } else {
            Vec::new()
        }
    }

    /// The plugin `$plugin`, contributing what `$answer` returns.
    macro_rules! fixture {
        ($manifest:expr, $plugin:ident, $answer:expr) => {{
            #[derive(Default)]
            struct $plugin;
            impl Plugin for $plugin {
                fn declare(d: &mut Declarations<Self>) {
                    d.provide::<dyn contract::v1::PromptContribution>();
                }
            }
            impl contract::v1::PromptContribution for $plugin {
                fn contribute(
                    &self,
                    _cx: &Call,
                    request: PromptContributionRequest,
                ) -> impl Future<Output = author::Result<PromptContributionResponse>> + Send
                {
                    let sections: author::Result<Vec<PromptSection>> = $answer(&request);
                    std::future::ready(
                        sections.map(|sections| PromptContributionResponse { sections }),
                    )
                }
            }
            bcode_plugin::StaticBundledPlugin::from_definition($manifest, || {
                fixture_definition!(
                    $plugin,
                    $manifest,
                    [(contract::SERVICE_DESCRIPTOR, bpdl::SERVICE_PACKAGES)]
                )
            })
        }};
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
                fixture!(GUIDE_MANIFEST, Guide, |request| Ok(guide(request))),
                fixture!(ALPHA_MANIFEST, Alpha, |_| Ok(vec![PromptSection::new(
                    "Alpha",
                    "First by plugin id."
                )])),
                fixture!(BROKEN_MANIFEST, Broken, |_| Err(author::Error::service(
                    "unavailable",
                    "broken contributor"
                ))),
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
        let guidance = collect(&state, session, "build", tools, None)
            .await
            .unwrap();
        let seen = SEEN.lock().unwrap().last().cloned().unwrap();
        // Without the tool its guidance names, the contributor declines.
        let without = collect(&state, session, "build", vec!["shell.run".into()], None).await;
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
    async fn harness_processes_opened_for_a_parent_answer_that_parent() {
        use bcode_plugin_sdk::prompt_contribution::PromptAudience;
        let state = state(&["test.guide"]);
        let session = SessionId::new();
        let scope = |opened_by_parent_tool| {
            Some(HarnessScope {
                instance_id: "claude-code",
                opened_by_parent_tool,
            })
        };
        let _ = collect(&state, session, "build", Vec::new(), scope(true)).await;
        let _ = collect(&state, session, "build", Vec::new(), scope(false)).await;
        let _ = collect(&state, session, "build", Vec::new(), None).await;
        drop(state);
        // Other tests share the record; keep this session's requests, in order.
        let seen: Vec<_> = SEEN
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.session_id == session.to_string())
            .cloned()
            .collect();
        let [delegated, attached, native] = seen.as_slice() else {
            panic!("expected three requests, saw {}", seen.len());
        };
        assert_eq!(delegated.audience, PromptAudience::ParentAgent);
        assert_eq!(delegated.harness_instance.as_deref(), Some("claude-code"));
        assert_eq!(attached.audience, PromptAudience::User);
        assert_eq!(native.audience, PromptAudience::User);
        assert_eq!(native.harness_instance, None);
    }

    #[tokio::test]
    async fn disabled_plugins_contribute_nothing() {
        let state = state(&["test.broken-guide"]);
        assert_eq!(
            collect(
                &state,
                SessionId::new(),
                "build",
                vec!["guide.tool".into()],
                None
            )
            .await,
            None
        );
        let none = state_without_contributors();
        assert_eq!(
            collect(&none, SessionId::new(), "build", Vec::new(), None).await,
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
