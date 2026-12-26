//! Native service and registration adapters.
use super::{QUESTION_INLINE_SURFACE, QUESTION_INTERACTION_KIND};
use bcode_plugin_models::interaction_controller::{controller_contract, durable_contract};
use bcode_plugin_sdk::{
    NativeServiceContext, ServiceBridgeRequest, ServiceBridgeResponse, ServiceEventEmitter,
    prepare_tool, tool_service,
};
use bcode_tool::{
    ToolCompatibilityAlias, ToolDefinition, ToolExchangeRequest, ToolExchangeResolution,
    ToolExchangeResponsePolicy, ToolInvocationRequest, ToolInvocationResponse, ToolList,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use serde_json::{Value, json};

/// The question plugin: serves its tools and the interaction controller contracts.
#[derive(Debug, Default)]
pub struct QuestionPlugin;

use super::question_background::{self, Opened};
use super::question_controller;
use super::question_interaction;
use super::{
    NormalizedQuestionRequest, QUESTION_EXCHANGE_SCHEMA, QuestionResolutionPayload,
    QuestionToolOutcome, TOOL_NAME, answered_outcome, dismissed_outcome, parse_question_request,
    unanswered_outcome,
};
#[cfg(feature = "tui")]
use super::{question_outcome_tui, question_tui};

impl Plugin for QuestionPlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn bcode_tool::contract::v2::Tool>()
            .provide::<dyn controller_contract::v1::InteractionController>()
            .provide::<dyn durable_contract::v1::InteractionDurable>();
    }
}

/// The `question` and `question.manage` tools.
impl bcode_tool::contract::v2::Tool for QuestionPlugin {
    fn list_tools(&self, _cx: &Call) -> impl Future<Output = author::Result<ToolList>> + Send {
        std::future::ready(Ok(list_tools()))
    }

    fn prepare_tool(
        &self,
        _cx: &Call,
        request: bcode_tool::ToolPreparationRequest,
    ) -> impl Future<Output = author::Result<bcode_tool::ToolPreparationResponse>> + Send {
        std::future::ready(
            prepare_tool(
                &request,
                [
                    question_tool_definition(),
                    question_background::manage_definition(),
                ],
                |_request, definition| {
                    Ok(
                        if definition.name == question_background::MANAGE_TOOL_NAME {
                            manage_policy_preparation()
                        } else {
                            question_policy_preparation()
                        },
                    )
                },
            )
            .map_err(author::Error::from),
        )
    }

    fn invoke_tool(
        &self,
        cx: &Call,
        request: ToolInvocationRequest,
        events: bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink<bcode_tool::ToolEvent>,
        _cancellation: bmux_plugin_sdk::ServiceCancellation,
    ) -> impl Future<Output = author::Result<ToolInvocationResponse>> + Send {
        std::future::ready(
            tool_service::invocation_context(
                cx,
                "bcode.question",
                ServiceEventEmitter::from_tool_events(events),
            )
            .map(|context| invoke_tool(&context, request)),
        )
    }
}

fn question_policy_preparation() -> bcode_plugin_sdk::ToolPolicyPreparation {
    bcode_plugin_sdk::ToolPolicyPreparation::read_only().with_identity(
        bcode_plugin_sdk::ToolPolicyIdentity {
            aliases: vec!["ask".to_string()],
            compatibility_aliases: vec![ToolCompatibilityAlias::new("opencode", "question")],
            capabilities: vec!["ask_user".to_string(), "interactive_question".to_string()],
            permission_category: Some("read".to_string()),
        },
    )
}

/// `question.manage` reaches only the questions the session itself asked.
fn manage_policy_preparation() -> bcode_plugin_sdk::ToolPolicyPreparation {
    bcode_plugin_sdk::ToolPolicyPreparation::read_only().with_identity(
        bcode_plugin_sdk::ToolPolicyIdentity {
            aliases: Vec::new(),
            compatibility_aliases: Vec::new(),
            // A turn that may not ask the user has no questions to manage either.
            capabilities: vec!["ask_user".to_string(), "interactive_question".to_string()],
            permission_category: Some("read".to_string()),
        },
    )
}

fn list_tools() -> ToolList {
    ToolList::with_runtime_stable_discovery(
        vec![
            question_tool_definition(),
            question_background::manage_definition(),
        ],
        |tool| {
            let policy = if tool.name == question_background::MANAGE_TOOL_NAME {
                manage_policy_preparation()
            } else {
                question_policy_preparation()
            };
            bcode_tool::ToolDiscoveryPolicy {
                capabilities: policy.identity.capabilities,
                ..bcode_tool::ToolDiscoveryPolicy::new(true)
            }
        },
    )
}

fn question_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: TOOL_NAME.to_string(),
        description: concat!(
            "Ask the user one or more concise questions during execution. The call returns at once ",
            "with a question id while the form stays open, and the answer arrives later as a message. ",
            "Ask as soon as you know you need an answer, before the work that depends on it; in the ",
            "same reply say what depends on the answer, then keep working on everything that does ",
            "not, without guessing it. When nothing else is left, just end your reply: the answer ",
            "still reaches you. Set wait=true only when nothing at all can proceed without it; the ",
            "call then returns the answer itself. Use question.manage to list, read or withdraw ",
            "open questions. ",
            "Use questions: [...] with canonical field names only. ",
            "Prefer optional questions; set required=true only when an empty answer is useless. ",
            "Use control=radio and selection_mode=single for exclusive choices, or ",
            "control=checkbox and selection_mode=multiple for checkboxes. ",
            "Use custom=false only when the answer must be one of the listed options. ",
            "Keep question text concise; put long context in assistant text before calling this tool. ",
            "Default ask aggressiveness is 5/10."
        )
        .to_string(),
        input_schema: canonical_input_schema(),
    }
}

fn canonical_input_schema() -> Value {
    json!({
        "type": "object",
        "required": ["questions"],
        "properties": {
            "wait": {
                "type": "boolean",
                "default": false,
                "description": "Block until the user answers. Only when nothing else can proceed."
            },
            "questions": {
                "type": "array",
                "minItems": 1,
                "items": {
                    "type": "object",
                    "required": ["question"],
                    "properties": {
                        "header": { "type": "string", "description": "Short label for this question" },
                        "question": { "type": "string", "description": "Complete concise question" },
                        "options": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["label"],
                                "properties": {
                                    "label": { "type": "string" },
                                    "value": { "type": "string" },
                                    "description": { "type": "string" }
                                }
                            }
                        },
                        "control": { "type": "string", "enum": ["radio", "checkbox"], "default": "radio" },
                        "selection_mode": { "type": "string", "enum": ["single", "multiple"], "default": "single" },
                        "custom": { "type": "boolean", "default": true },
                        "custom_mode": { "type": "string", "enum": ["exclusive", "additional"], "default": "additional" },
                        "required": { "type": "boolean", "default": false },
                        "multiple": { "type": "boolean", "description": "Compatibility field; prefer selection_mode" }
                    }
                }
            }
        }
    })
}

fn invoke_tool(
    context: &NativeServiceContext,
    invocation: ToolInvocationRequest,
) -> ToolInvocationResponse {
    if invocation.name == question_background::MANAGE_TOOL_NAME {
        return question_background::manage(
            &context.bridge,
            &invocation.tool_call_id,
            invocation.arguments,
        )
        .map_or_else(tool_error, tool_text);
    }
    if invocation.name != TOOL_NAME && invocation.name != "ask" {
        return tool_error(format!("unsupported question tool: {}", invocation.name));
    }
    let wait = match super::wait_requested(&invocation.arguments) {
        Ok(wait) => wait,
        Err(error) => return tool_error(error),
    };
    let request = match parse_question_request(invocation.arguments) {
        Ok(request) => request,
        Err(error) => return tool_error(error),
    };
    let exchange_id = format!("{}-question", invocation.tool_call_id);
    if !wait {
        match question_background::open(
            &context.bridge,
            &invocation.tool_call_id,
            &exchange_id,
            &request,
        ) {
            Ok(Opened::Pending(interaction)) => {
                return tool_text(question_background::pending_result(&interaction));
            }
            Ok(Opened::NoConsumer) => {
                return question_outcome_from_exchange(
                    &request,
                    ToolExchangeResolution::NoCompatibleConsumer,
                )
                .map_or_else(tool_error, |outcome| {
                    question_response(&invocation.tool_call_id, &outcome)
                });
            }
            Ok(Opened::Unsupported) => {}
            Err(error) => return tool_error(error),
        }
    }
    let exchange = ServiceBridgeRequest::Exchange(ToolExchangeRequest {
        invocation_id: invocation.tool_call_id.clone(),
        exchange_id,
        producer_id: "bcode.question".to_string(),
        schema: QUESTION_EXCHANGE_SCHEMA.to_string(),
        schema_version: 1,
        payload: question_background::payload(&request),
        response_policy: if request.questions.iter().any(|question| question.required) {
            ToolExchangeResponsePolicy::Required
        } else {
            ToolExchangeResponsePolicy::Optional
        },
    });
    let response = match context.bridge.request(&exchange) {
        Ok(ServiceBridgeResponse::Exchange(response)) => response,
        Ok(_) => {
            return tool_error("question exchange returned unexpected bridge response".to_string());
        }
        Err(error) => {
            return tool_error(format!("question exchange failed: {error}"));
        }
    };
    let outcome = match question_outcome_from_exchange(&request, response) {
        Ok(outcome) => outcome,
        Err(error) => return tool_error(error),
    };
    question_response(&invocation.tool_call_id, &outcome)
}

fn question_outcome_from_exchange(
    request: &NormalizedQuestionRequest,
    resolution: ToolExchangeResolution,
) -> Result<QuestionToolOutcome, String> {
    match resolution {
        ToolExchangeResolution::Responded { payload } => {
            let payload = serde_json::from_value::<QuestionResolutionPayload>(payload)
                .map_err(|error| format!("invalid question response payload: {error}"))?;
            Ok(match payload {
                QuestionResolutionPayload::Answered { questions } => {
                    answered_outcome(request, questions)?
                }
                QuestionResolutionPayload::Unanswered => unanswered_outcome(request),
                QuestionResolutionPayload::Dismissed => dismissed_outcome(request),
            })
        }
        ToolExchangeResolution::NoCompatibleConsumer
            if !request.questions.iter().any(|question| question.required) =>
        {
            Ok(unanswered_outcome(request))
        }
        ToolExchangeResolution::Cancelled => {
            Err(question_controller::EXCHANGE_CANCELLED.to_string())
        }
        ToolExchangeResolution::TimedOut => Err("question exchange timed out".to_string()),
        ToolExchangeResolution::NoCompatibleConsumer => {
            Err("required question has no compatible consumer".to_string())
        }
        ToolExchangeResolution::ConsumerDetached => {
            Err("question exchange consumer detached".to_string())
        }
        ToolExchangeResolution::Failed { code, message } => {
            Err(format!("question exchange failed ({code}): {message}"))
        }
    }
}

fn question_response(
    interaction_id: &str,
    outcome: &QuestionToolOutcome,
) -> ToolInvocationResponse {
    question_controller::durable_question_response(interaction_id, outcome)
        .unwrap_or_else(|()| tool_error("question outcome could not be encoded".into()))
}

const fn tool_text(output: String) -> ToolInvocationResponse {
    ToolInvocationResponse {
        output,
        is_error: false,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

const fn tool_error(output: String) -> ToolInvocationResponse {
    ToolInvocationResponse {
        output,
        is_error: true,
        content: Vec::new(),
        full_output: None,
        result: None,
    }
}

#[cfg(test)]
mod shared_definition_tests {
    use super::*;

    #[test]
    fn portable_controller_registration_does_not_require_terminal_packaging() {
        let registry = question_interaction_registry();
        assert!(registry.supports(QUESTION_INTERACTION_KIND));
        let adapter = question_interaction_adapter("web");
        assert!(adapter.supports(QUESTION_EXCHANGE_SCHEMA, 1));
        assert!(!adapter.supports(QUESTION_EXCHANGE_SCHEMA, 2));
        assert_eq!(adapter.tui_surface_kind, None);
        assert_eq!(adapter.platform_id, "web");
    }

    #[test]
    fn shared_factory_creates_distinct_question_instances_and_frontend() {
        let definition = plugin_definition();
        let context: bcode_plugin_sdk::definition::PluginCreateContext =
            serde_json::from_value(serde_json::json!({
                "runtime_scope": "00000000-0000-0000-0000-000000000001",
                "instance": "00000000-0000-0000-0000-000000000002",
                "role": "backend",
            }))
            .expect("host scope");
        let first = definition.create(context.clone()).expect("first instance");
        let mut second_context = context.clone();
        second_context.instance =
            serde_json::from_value(serde_json::json!("00000000-0000-0000-0000-000000000003"))
                .expect("second host instance identity");
        let second = definition.create(second_context).expect("second instance");
        assert!(!std::sync::Arc::ptr_eq(&first, &second));
        let mut frontend = context;
        frontend.role = bcode_plugin_sdk::definition::ComponentRole::Frontend;
        assert!(definition.create(frontend).is_ok());
    }

    #[test]
    fn definition_discovery_keeps_question_identity_and_contract() {
        let metadata = plugin_definition().metadata;
        assert_eq!(metadata.plugin_id, "bcode.question");
        assert_eq!(metadata.version, "0.0.1");
        assert_eq!(
            metadata.roles,
            vec![
                bcode_plugin_sdk::definition::ComponentRole::Backend,
                bcode_plugin_sdk::definition::ComponentRole::Frontend,
            ]
        );
        for interface in [
            bcode_tool::contract::INTERFACE_ID_STR,
            controller_contract::INTERFACE_ID_STR,
            durable_contract::INTERFACE_ID_STR,
        ] {
            assert!(
                metadata
                    .contracts
                    .iter()
                    .any(|contract| contract.interface_id.as_str() == interface),
                "{interface}"
            );
        }
    }
}

/// Component capabilities retained by the same shared plugin instance.
#[must_use]
pub fn product_registrations() -> bcode_plugin_sdk::definition::ProductRegistrations {
    bcode_plugin_sdk::definition::ProductRegistrations {
        interactions: Some(question_interaction_registry),
        #[cfg(feature = "tui")]
        frontend: Some(question_tui_registry),
        ..bcode_plugin_sdk::definition::ProductRegistrations::default()
    }
}

bcode_plugin_sdk::declared_plugin!(
    QuestionPlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            bcode_tool::contract::SERVICE_DESCRIPTOR,
            bcode_tool::bpdl::SERVICE_PACKAGES
        ),
        (
            controller_contract::SERVICE_DESCRIPTOR,
            bcode_plugin_models::interaction_controller::bpdl::SERVICE_PACKAGES
        ),
        (
            durable_contract::SERVICE_DESCRIPTOR,
            bcode_plugin_models::interaction_controller::bpdl::SERVICE_PACKAGES
        ),
    ],
    frontend = product_registrations(),
);

/// Declare that `platform_id` can answer question exchanges. Only the `tui` platform is given
/// a terminal surface kind.
#[must_use]
pub fn question_interaction_adapter(
    platform_id: &str,
) -> bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability {
    bcode_plugin_sdk::interaction::PluginInteractionAdapterCapability {
        producer_id: "bcode.question".to_owned(),
        exchange_schema: QUESTION_EXCHANGE_SCHEMA.to_owned(),
        min_schema_version: 1,
        max_schema_version: 1,
        platform_id: platform_id.to_owned(),
        priority: 100,
        interaction_kind: QUESTION_INTERACTION_KIND.to_owned(),
        tui_surface_kind: (platform_id == "tui").then(|| QUESTION_INLINE_SURFACE.to_owned()),
    }
}

/// A registry holding the question interaction controller.
#[must_use]
pub fn question_interaction_registry() -> bcode_plugin_sdk::interaction::PluginInteractionRegistry {
    let mut registry = bcode_plugin_sdk::interaction::PluginInteractionRegistry::default();
    registry.register_interaction::<question_interaction::QuestionInteractionController>();
    registry
}

/// The terminal frontend: question key bindings, the interactive question surface and the
/// question outcome visual.
#[cfg(feature = "tui")]
#[must_use]
pub fn question_tui_registry() -> bcode_plugin_sdk::tui::PluginTuiRegistry {
    let mut registry = bcode_plugin_sdk::tui::PluginTuiRegistry::default();
    question_tui::register_keymap(&mut registry);
    // Questions wait durably, so terminals open them from the committed snapshot.
    registry.register_canonical_interactive_surface::<
        question_interaction::QuestionInteractionController,
        question_tui::QuestionTerminalRenderer,
    >();
    registry.register_visual_adapter(
        ["question-outcome-component"],
        Box::new(question_outcome_tui::QuestionOutcomeTuiVisualAdapter),
    );
    registry
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        MAX_OPTIONS_PER_QUESTION, MAX_QUESTION_TEXT_BYTES, MAX_QUESTIONS, Question,
        QuestionAnswerPayload, QuestionControl, QuestionCustomMode, QuestionOption,
        QuestionRequestStatus, QuestionSelectionMode, QuestionStatus, SelectedAnswer,
        format_question_outcome_output,
    };

    #[test]
    fn durable_completion_uses_the_live_question_result_formatter() {
        let request = outcome_request();
        let outcome = dismissed_outcome(&request);
        let live = question_response("original-invocation", &outcome);
        let recovered =
            question_controller::durable_question_response("original-invocation", &outcome)
                .unwrap();
        assert_eq!(
            serde_json::to_value(live).unwrap(),
            serde_json::to_value(recovered).unwrap()
        );
    }

    /// A pending question is always a durable wait, which a terminal opens from the committed
    /// snapshot. Without a renderer for it the question can be seen but never answered.
    #[cfg(feature = "tui")]
    #[test]
    fn terminal_opens_a_question_from_its_committed_snapshot() {
        let controller =
            question_interaction::QuestionInteractionController::new(outcome_request());
        let snapshot = serde_json::to_value(controller.snapshot()).unwrap();
        let registry = question_tui_registry();
        let mut open =
            Box::pin(registry.open_canonical(crate::QUESTION_INTERACTION_KIND, snapshot));
        let std::task::Poll::Ready(surface) = open
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
        else {
            panic!("opening a committed question performs no asynchronous work");
        };
        let mut surface = surface.expect("the question renderer opens committed snapshots");
        assert!(surface.preferred_height(80) > 0);
    }

    fn outcome_request() -> NormalizedQuestionRequest {
        NormalizedQuestionRequest {
            questions: vec![Question {
                header: None,
                text: "Proceed?".to_owned(),
                options: vec![QuestionOption {
                    label: "Yes".to_owned(),
                    value: Some("yes".to_owned()),
                    description: None,
                }],
                control: QuestionControl::Radio,
                selection_mode: QuestionSelectionMode::Single,
                custom: false,
                custom_mode: QuestionCustomMode::Additional,
                required: false,
            }],
            submit_on_choice: false,
        }
    }

    #[test]
    fn string_only_options_produce_model_visible_labels_and_values() {
        let request = parse_question_request(json!({
            "question": "Which approach?",
            "options": ["Use SQLite", "Use Postgres"]
        }))
        .expect("string-only options");
        let outcome = answered_outcome(
            &request,
            vec![QuestionAnswerPayload {
                question_index: 0,
                selected: vec!["Use SQLite".to_owned()],
                custom: None,
            }],
        )
        .expect("answered outcome");

        assert_eq!(outcome.questions[0].question, "Which approach?");
        assert_eq!(
            outcome.questions[0].selected,
            [SelectedAnswer {
                label: "Use SQLite".to_owned(),
                value: "Use SQLite".to_owned(),
            }]
        );
        let output = format_question_outcome_output(&outcome);
        assert!(output.contains("Which approach?"));
        assert!(output.contains("selected=[Use SQLite]"));
    }

    #[test]
    fn explicit_option_value_remains_distinct_from_model_visible_label() {
        let request = parse_question_request(json!({
            "question": "Which database?",
            "options": [{"label": "Use SQLite", "value": "sqlite"}]
        }))
        .expect("valued option");
        let outcome = answered_outcome(
            &request,
            vec![QuestionAnswerPayload {
                question_index: 0,
                selected: vec!["sqlite".to_owned()],
                custom: None,
            }],
        )
        .expect("answered outcome");

        assert_eq!(
            outcome.questions[0].selected,
            [SelectedAnswer {
                label: "Use SQLite".to_owned(),
                value: "sqlite".to_owned(),
            }]
        );
    }

    #[test]
    fn question_request_bounds_reject_oversized_collections_and_text() {
        let too_many = (0..=MAX_QUESTIONS)
            .map(|index| json!({"question": format!("Question {index}")}))
            .collect::<Vec<_>>();
        assert!(parse_question_request(json!({"questions": too_many})).is_err());

        assert!(
            parse_question_request(json!({
                "question": "x".repeat(MAX_QUESTION_TEXT_BYTES + 1)
            }))
            .is_err()
        );

        let too_many_options = (0..=MAX_OPTIONS_PER_QUESTION)
            .map(|index| format!("Option {index}"))
            .collect::<Vec<_>>();
        assert!(
            parse_question_request(json!({
                "question": "Choose",
                "options": too_many_options
            }))
            .is_err()
        );
    }

    #[test]
    fn question_exchange_defines_optional_and_required_no_consumer_outcomes() {
        let optional = outcome_request();
        let optional_outcome =
            question_outcome_from_exchange(&optional, ToolExchangeResolution::NoCompatibleConsumer)
                .expect("optional question may continue unanswered");
        assert_eq!(optional_outcome.status, QuestionRequestStatus::Unanswered);
        assert!(
            optional_outcome
                .questions
                .iter()
                .all(|question| question.status == QuestionStatus::Unanswered)
        );

        let mut required = optional;
        required.questions[0].required = true;
        assert_eq!(
            question_outcome_from_exchange(&required, ToolExchangeResolution::NoCompatibleConsumer,),
            Err("required question has no compatible consumer".to_owned())
        );
    }

    #[test]
    fn question_exchange_preserves_cancellation_detach_and_failure_semantics() {
        let request = outcome_request();
        assert_eq!(
            question_outcome_from_exchange(&request, ToolExchangeResolution::Cancelled),
            Err("question exchange cancelled".to_owned())
        );
        assert_eq!(
            question_outcome_from_exchange(&request, ToolExchangeResolution::ConsumerDetached),
            Err("question exchange consumer detached".to_owned())
        );
        assert_eq!(
            question_outcome_from_exchange(
                &request,
                ToolExchangeResolution::Failed {
                    code: "route_failed".to_owned(),
                    message: "consumer unavailable".to_owned(),
                },
            ),
            Err("question exchange failed (route_failed): consumer unavailable".to_owned())
        );
    }

    #[test]
    fn question_owner_prepares_catalog_policy_identity() {
        let policy = question_policy_preparation();
        assert!(!policy.requires_permission);
        assert_eq!(policy.identity.aliases, vec!["ask"]);
        assert_eq!(
            policy.identity.compatibility_aliases,
            vec![ToolCompatibilityAlias::new("opencode", "question")]
        );
        assert_eq!(
            policy.identity.capabilities,
            vec!["ask_user", "interactive_question"]
        );
        assert_eq!(policy.identity.permission_category.as_deref(), Some("read"));
    }

    #[test]
    fn parses_canonical_wrapped_schema() {
        let request = parse_question_request(json!({
            "questions": [{
                "header": "Scope",
                "question": "What should I do?",
                "options": [{ "label": "Fix", "value": "fix" }],
                "control": "checkbox",
                "selection_mode": "multiple",
                "custom": false,
                "required": true
            }]
        }))
        .unwrap();
        assert_eq!(request.questions.len(), 1);
        assert_eq!(request.questions[0].control, QuestionControl::Checkbox);
        assert_eq!(
            request.questions[0].selection_mode,
            QuestionSelectionMode::Multiple
        );
        assert!(request.questions[0].required);
    }

    #[test]
    fn parses_single_question_root_and_string_options() {
        let request = parse_question_request(json!({
            "question": "Proceed?",
            "options": ["Yes", "No"]
        }))
        .unwrap();
        assert_eq!(request.questions[0].options[0].label, "Yes");
        assert_eq!(
            request.questions[0].custom_mode,
            QuestionCustomMode::Additional
        );
    }

    #[test]
    fn parses_root_array_and_key_casing() {
        let request = parse_question_request(json!([{
            "Question": "Pick some?",
            "Selection-Mode": "multiple",
            "CustomMode": "exclusive"
        }]))
        .unwrap();
        assert_eq!(
            request.questions[0].selection_mode,
            QuestionSelectionMode::Multiple
        );
        assert_eq!(request.questions[0].control, QuestionControl::Checkbox);
        assert_eq!(
            request.questions[0].custom_mode,
            QuestionCustomMode::Exclusive
        );
    }

    #[test]
    fn parses_multiple_compatibility_field() {
        let request = parse_question_request(json!({
            "questions": [{ "question": "Pick?", "multiple": true }]
        }))
        .unwrap();
        assert_eq!(
            request.questions[0].selection_mode,
            QuestionSelectionMode::Multiple
        );
        assert_eq!(request.questions[0].control, QuestionControl::Checkbox);
    }

    #[test]
    fn waiting_is_opt_in_and_checked() {
        assert_eq!(crate::wait_requested(&json!({"question": "Q?"})), Ok(false));
        assert_eq!(
            crate::wait_requested(&json!([{"question": "Q?"}])),
            Ok(false)
        );
        assert_eq!(crate::wait_requested(&json!({"Wait": true})), Ok(true));
        assert!(crate::wait_requested(&json!({"wait": "yes"})).is_err());
    }

    #[test]
    fn rejects_semantic_aliases() {
        let error = parse_question_request(json!({ "prompt": "Unsupported alias?" })).unwrap_err();
        assert!(error.contains("missing `question`"));
    }
}
