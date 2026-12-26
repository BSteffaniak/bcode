//! Bcode instructions delivered to a managed harness process next to its own system prompt.
//!
//! Harnesses bring their own base prompt, environment and repository facts and tool rules, so
//! the host does not send its native system prompt. It composes a short supplement from the
//! Bcode-specific sections `[harness.context]` enables: plugin contributions
//! (`prompt-contribution/v1`, asked with the harness instance and the bridged tools), the
//! user's own instructions file, the user-authority guidance, and the configured extra text.
//!
//! The context is request-only: it is composed for each delivered Open (new or resumed
//! process) and attached to the delivered copy of the request, never to the admitted or
//! canonical request, so it does not become durable session content and a retried Open is not
//! a conflicting duplicate when configuration changes.

use bcode_harness_models::{HarnessContext, HarnessInstance, HarnessOpenRequest};
use bcode_session_models::SessionId;
use std::path::Path;

use crate::ServerState;
use crate::prompt_contributions::HarnessScope;

/// First line of every harness context, framing what follows.
const PREAMBLE: &str = "You are running inside Bcode, which manages this session and shows \
your replies to the user. These Bcode instructions supplement your own; where they conflict \
with your harness's safety or permission rules, those rules win.";

/// The context for the process `open` starts or resumes, or `None` when configuration turns
/// it off or nothing is enabled.
///
/// `opened_by_parent_tool` says the host admitted this Open for a parent session's tool call,
/// so the replies go to that parent's model. `config_dir` holds the user's instructions file.
pub(super) async fn compose(
    state: &ServerState,
    open: &HarnessOpenRequest,
    instance: &HarnessInstance,
    opened_by_parent_tool: bool,
    config_dir: Option<&Path>,
) -> Option<HarnessContext> {
    let session_id = open.session_id.parse::<SessionId>().ok()?;
    let settings = state
        .session_config(session_id)
        .await
        .harness
        .context
        .effective_for_instance(&instance.instance_id);
    if settings.mode == bcode_config::HarnessContextMode::Off {
        return None;
    }
    let guidance = if settings.sections.plugin_contributions {
        let agent_id = crate::session_agent_selection(state, session_id).await;
        let offered = open
            .bridged_tools
            .iter()
            .map(|tool| tool.canonical_name.clone())
            .collect();
        crate::prompt_contributions::collect(
            state,
            session_id,
            &agent_id,
            offered,
            Some(HarnessScope {
                instance_id: &instance.instance_id,
                opened_by_parent_tool,
            }),
        )
        .await
    } else {
        None
    };
    let mut sections = Vec::new();
    if let Some(guidance) = guidance {
        sections.push(format!("Plugin guidance:\n\n{guidance}"));
    }
    let instructions_at = sections.len();
    if settings.sections.user_authority {
        sections.push(crate::USER_AUTHORITY_PROMPT.to_owned());
    }
    if !settings.text.trim().is_empty() {
        sections.push(settings.text.trim().to_owned());
    }
    if settings.sections.user_instructions
        && let Some(config_dir) = config_dir
    {
        // The user's file can be long, so it gets the room the short sections leave.
        let others = assemble(&sections, settings.max_chars);
        let others = others.as_deref().unwrap_or(PREAMBLE);
        let instructions = crate::user_instructions::for_harness(
            state,
            session_id,
            config_dir,
            settings
                .max_chars
                .saturating_sub(others.chars().count() + 2),
            bcode_harness_models::MAX_HARNESS_TEXT_BYTES.saturating_sub(others.len() + 2),
        )
        .await;
        if let Some(instructions) = instructions {
            sections.insert(instructions_at, instructions);
        }
    }
    assemble(&sections, settings.max_chars).map(|text| HarnessContext { text })
}

/// The preamble and as many whole sections, in order, as fit within `max_chars` characters and
/// the contract's byte bound; `None` when no section fits or there are none.
fn assemble(sections: &[String], max_chars: usize) -> Option<String> {
    let mut text = PREAMBLE.to_owned();
    let mut chars = text.chars().count();
    let mut included = false;
    for section in sections {
        let added = section.chars().count() + 2;
        if chars + added > max_chars
            || text.len() + section.len() + 2 > bcode_harness_models::MAX_HARNESS_TEXT_BYTES
        {
            continue;
        }
        text.push_str("\n\n");
        text.push_str(section);
        chars += added;
        included = true;
    }
    included.then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(instance_id: &str) -> HarnessInstance {
        HarnessInstance {
            instance_id: instance_id.into(),
            plugin_id: "plugin".into(),
            executable: "/native".into(),
            config_namespace: "/config".into(),
            auth: bcode_harness_models::HarnessAuthBinding {
                provider_id: "auth".into(),
                profile: "profile".into(),
                credential_namespace: "credentials".into(),
                custody: bcode_harness_models::HarnessAuthCustody::NativeManaged,
            },
        }
    }

    fn open(session_id: SessionId) -> HarnessOpenRequest {
        HarnessOpenRequest {
            open_id: "open".into(),
            session_id: session_id.to_string(),
            generation: 1,
            working_directory: "/workspace".into(),
            resume: None,
            parent_assistance: None,
            bridged_tools: Vec::new(),
            context: None,
        }
    }

    #[tokio::test]
    async fn delivered_context_follows_the_sessions_configuration() {
        let state = crate::tests::test_server_state(crate::SessionManager::default());
        let session = SessionId::new();
        let open = open(session);
        let context = compose(&state, &open, &instance("claude-code"), false, None)
            .await
            .unwrap();
        assert!(context.text.starts_with(PREAMBLE));
        assert!(context.text.contains(crate::USER_AUTHORITY_PROMPT));
        assert!(context.validate().is_ok());

        let mut config = state.startup_config.clone();
        config.harness.context.text = "Prefer pages for diagrams.".into();
        config.harness.context.instances.insert(
            "claude-code".into(),
            bcode_config::HarnessContextOverride {
                mode: Some(bcode_config::HarnessContextMode::Off),
                ..Default::default()
            },
        );
        config.harness.context.sections.user_authority = false;
        state.session_configs.lock().await.insert(session, config);
        assert_eq!(
            compose(&state, &open, &instance("claude-code"), false, None).await,
            None
        );
        let codex = compose(&state, &open, &instance("codex"), false, None)
            .await
            .unwrap();
        drop(state);
        assert_eq!(
            codex.text,
            format!("{PREAMBLE}\n\nPrefer pages for diagrams.")
        );
    }

    #[tokio::test]
    async fn the_users_instructions_come_before_bcodes_guidance_and_never_displace_it() {
        let state = crate::tests::test_server_state(crate::SessionManager::default());
        let session = SessionId::new();
        let open = open(session);
        let instance = instance("claude-code");
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("AGENTS.md");
        std::fs::write(&file, "Answer in plain words.\n").unwrap();
        let config_dir = Some(directory.path());

        let short = compose(&state, &open, &instance, false, config_dir)
            .await
            .unwrap()
            .text;
        let instructions = short.find("Answer in plain words.").unwrap();
        assert!(instructions < short.find(crate::USER_AUTHORITY_PROMPT).unwrap());
        // A delegated agent works in the same environment and follows the same instructions.
        let delegated = compose(&state, &open, &instance, true, config_dir).await;
        assert!(delegated.unwrap().text.contains("Answer in plain words."));

        std::fs::write(&file, "x".repeat(60_000)).unwrap();
        let long = compose(&state, &open, &instance, false, config_dir)
            .await
            .unwrap()
            .text;
        assert!(long.contains("[User instructions truncated: omitted "));
        assert!(long.ends_with(crate::USER_AUTHORITY_PROMPT));
        assert!(long.chars().count() <= bcode_config::DEFAULT_HARNESS_CONTEXT_MAX_CHARS);

        let mut config = state.startup_config.clone();
        config.harness.context.sections.user_instructions = false;
        state.session_configs.lock().await.insert(session, config);
        let off = compose(&state, &open, &instance, false, config_dir).await;
        drop(state);
        assert!(!off.unwrap().text.contains("User instructions"));
    }

    #[test]
    fn sections_follow_the_preamble_in_order() {
        let text = assemble(&["one".to_owned(), "two".to_owned()], 10_000).unwrap();
        assert_eq!(text, format!("{PREAMBLE}\n\none\n\ntwo"));
    }

    #[test]
    fn nothing_is_delivered_without_sections() {
        assert_eq!(assemble(&[], 10_000), None);
    }

    #[test]
    fn sections_past_the_limit_are_left_out_whole() {
        let budget = PREAMBLE.chars().count() + 2 + 5;
        let text = assemble(&["x".repeat(50), "short".to_owned(), "y".repeat(3)], budget).unwrap();
        assert_eq!(text, format!("{PREAMBLE}\n\nshort"));
        assert_eq!(assemble(&["x".repeat(50)], budget), None);
    }
}
