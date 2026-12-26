//! Tools that the caller left out are neither offered nor run, on any generation path.
#![cfg(feature = "testing")]

use bcode::{
    Agent, AgentBuilder, AgentConfig, AgentTurnRequest, AllowAllPolicy, BcodeError,
    GenerateObjectBuilder, GenerateTextBuilder, ModelContentBlock, ModelMiddleware,
    ObjectStreamItem, ProviderError, ProviderErrorCategory, ProviderRoundPlan,
    ProviderRoundPlanContext, ProviderRoundPlanner, ProviderTurnEvent, RuntimeError, RuntimeFuture,
    ScopedAgentStreamItem, StopReason, StreamObjectBuilder, StreamTextBuilder, TextStreamItem,
    ToolCall, ToolDefinition, ToolPolicyOperation, TypedTool,
    testing::{ScriptedProvider, ScriptedProviderProbe, ScriptedProviderTurn},
};
use schemars::JsonSchema;
use serde::Deserialize;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

const ANSWER: &str = r#"{"value":"done"}"#;

#[derive(Debug, Deserialize, JsonSchema)]
struct Output {
    value: String,
}

#[derive(Debug, Clone, Copy)]
enum Path {
    Text,
    Object,
    TextStream,
    ObjectStream,
    ScopedStream,
}

const PATHS: [Path; 5] = [
    Path::Text,
    Path::Object,
    Path::TextStream,
    Path::ObjectStream,
    Path::ScopedStream,
];

fn definition(name: &str) -> ToolDefinition {
    ToolDefinition {
        name: name.to_owned(),
        description: format!("test tool {name}"),
        input_schema: serde_json::json!({"type": "object"}),
    }
}

fn call(name: &str) -> ToolCall {
    ToolCall {
        id: format!("call-{name}"),
        name: name.to_owned(),
        arguments: serde_json::json!({}),
    }
}

#[derive(Default)]
struct Runs {
    allowed: Arc<AtomicUsize>,
    left_out: Arc<AtomicUsize>,
}

/// Agent with a read-only tool `allowed` and a mutating tool `left_out`.
///
/// Its permission policy allows every call, so only the limits under test can stop one.
fn agent(runs: &Runs) -> AgentBuilder {
    let tool = |name: &str, operation| {
        TypedTool::<serde_json::Value, String>::new(name, "test tool").policy_operation(operation)
    };
    let handler = |count: &Arc<AtomicUsize>| {
        let count = Arc::clone(count);
        move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            Ok("ran".to_owned())
        }
    };
    Agent::builder()
        .custom_permission_policy(AllowAllPolicy)
        .typed_tool(
            tool("allowed", ToolPolicyOperation::ReadOnly),
            handler(&runs.allowed),
        )
        .typed_tool(
            tool("left_out", ToolPolicyOperation::Mutating),
            handler(&runs.left_out),
        )
}

/// Scripted provider round that calls both tools.
fn call_both() -> ScriptedProviderTurn {
    ScriptedProviderTurn::new().events([
        ProviderTurnEvent::TurnStarted,
        ProviderTurnEvent::ToolCallFinished {
            call: call("allowed"),
        },
        ProviderTurnEvent::ToolCallFinished {
            call: call("left_out"),
        },
        ProviderTurnEvent::TurnFinished {
            stop_reason: StopReason::ToolCall,
        },
    ])
}

/// Names of the tools offered in provider request `index`.
fn offered(probe: &ScriptedProviderProbe, index: usize) -> Vec<String> {
    probe.requests()[index]
        .request
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect()
}

/// Call ID and error flag of every tool result in provider request `index`.
fn results(probe: &ScriptedProviderProbe, index: usize) -> Vec<(String, bool)> {
    probe.requests()[index]
        .request
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ModelContentBlock::ToolResult { result } => {
                Some((result.call_id.clone(), result.is_error))
            }
            _ => None,
        })
        .collect()
}

/// Run one turn to its answer through `path`.
async fn drive(path: Path, builder: AgentBuilder, mut provider: ScriptedProvider) {
    match path {
        Path::Text => {
            let response = GenerateTextBuilder::from_agent(builder)
                .prompt("go")
                .run(&mut provider)
                .await
                .expect("text generation");
            assert_eq!(response.text, ANSWER);
        }
        Path::Object => {
            let output: Output = GenerateObjectBuilder::from_agent(builder)
                .prompt("go")
                .run(&mut provider)
                .await
                .expect("object generation");
            assert_eq!(output.value, "done");
        }
        Path::TextStream => {
            let mut stream = StreamTextBuilder::from_agent(builder)
                .prompt("go")
                .run(provider);
            let mut finished = false;
            while let Some(item) = stream.next().await {
                match item {
                    TextStreamItem::Finished(_) => finished = true,
                    TextStreamItem::Error(error) => panic!("text stream failed: {error}"),
                    _ => {}
                }
            }
            assert!(finished);
        }
        Path::ObjectStream => {
            let mut stream = StreamObjectBuilder::<Output>::from_agent(builder)
                .prompt("go")
                .run(provider);
            let mut finished = false;
            while let Some(item) = stream.next().await {
                match item {
                    ObjectStreamItem::Finished { .. } => finished = true,
                    ObjectStreamItem::Error(error) => panic!("object stream failed: {error}"),
                    _ => {}
                }
            }
            assert!(finished);
        }
        Path::ScopedStream => {
            let mut stream = builder.build().stream(provider, "go");
            let mut finished = false;
            while let Some(item) = stream.next().await {
                match item {
                    ScopedAgentStreamItem::Finished(_) => finished = true,
                    ScopedAgentStreamItem::Error(error) => panic!("scoped stream failed: {error}"),
                    ScopedAgentStreamItem::Event(_) => {}
                }
            }
            assert!(finished);
        }
    }
}

/// Run one scripted turn that calls both tools, and check what was offered and run.
async fn assert_only_allowed_runs(path: Path, configure: impl Fn(AgentBuilder) -> AgentBuilder) {
    let runs = Runs::default();
    let provider =
        ScriptedProvider::new([call_both(), ScriptedProviderTurn::complete_text(ANSWER)]);
    let probe = provider.probe();
    drive(path, configure(agent(&runs)), provider).await;

    assert_eq!(probe.requests().len(), 2, "{path:?}");
    for index in 0..2 {
        assert_eq!(offered(&probe, index), ["allowed"], "{path:?}");
    }
    assert_eq!(
        results(&probe, 1),
        [
            ("call-allowed".to_owned(), false),
            ("call-left_out".to_owned(), true)
        ],
        "{path:?}"
    );
    assert_eq!(runs.allowed.load(Ordering::SeqCst), 1, "{path:?}");
    assert_eq!(runs.left_out.load(Ordering::SeqCst), 0, "{path:?}");
}

#[tokio::test]
async fn restricted_tool_is_neither_offered_nor_run() {
    for path in PATHS {
        assert_only_allowed_runs(path, |agent| agent.restrict_tools(["allowed"])).await;
    }
}

#[tokio::test]
async fn read_only_agent_neither_offers_nor_runs_other_tools() {
    for path in PATHS {
        assert_only_allowed_runs(path, AgentBuilder::read_only_tools).await;
    }
}

/// Replaces the offered tools of every request.
struct OfferTools(Vec<ToolDefinition>);

impl ModelMiddleware for OfferTools {
    fn before_request(&self, mut request: AgentTurnRequest) -> bcode::Result<AgentTurnRequest> {
        request.tools.clone_from(&self.0);
        Ok(request)
    }
}

#[tokio::test]
async fn middleware_narrows_what_one_request_runs() {
    for path in PATHS {
        assert_only_allowed_runs(path, |agent| {
            agent.middleware_layer(OfferTools(vec![definition("allowed")]))
        })
        .await;
    }
}

#[tokio::test]
async fn middleware_cannot_offer_a_tool_that_the_agent_does_not_enable() {
    for path in PATHS {
        assert_only_allowed_runs(path, |agent| {
            agent
                .restrict_tools(["allowed"])
                .middleware_layer(OfferTools(vec![
                    definition("allowed"),
                    definition("left_out"),
                    definition("never_registered"),
                ]))
        })
        .await;
    }
}

/// Profiles that switch `left_out` off: one that names nothing else, and a mixed one.
fn profiles() -> [AgentConfig; 2] {
    let profile = |tools: &[(&str, bool)]| AgentConfig {
        tools: tools
            .iter()
            .map(|(name, enabled)| ((*name).to_owned(), *enabled))
            .collect(),
        ..AgentConfig::default()
    };
    [
        profile(&[("left_out", false)]),
        profile(&[("allowed", true), ("left_out", false)]),
    ]
}

/// Apply a profile, but keep the policy that allows every call.
fn with_profile(agent: AgentBuilder, profile: AgentConfig) -> AgentBuilder {
    agent
        .agent_config(profile)
        .custom_permission_policy(AllowAllPolicy)
}

#[tokio::test]
async fn tool_that_the_profile_switches_off_is_neither_offered_nor_run() {
    for profile in profiles() {
        for path in PATHS {
            assert_only_allowed_runs(path, |agent| with_profile(agent, profile.clone())).await;
        }
    }
}

/// Offers `left_out` only in the first round, and a tool that the turn lacks in every round.
struct DropLeftOutAfterFirstRound;

impl ProviderRoundPlanner for DropLeftOutAfterFirstRound {
    fn plan_round<'a>(
        &'a self,
        context: ProviderRoundPlanContext<'a>,
    ) -> RuntimeFuture<'a, ProviderRoundPlan> {
        let mut request = context.proposed_request.clone();
        if context.round > 0 {
            request.tools.retain(|tool| tool.name != "left_out");
        }
        request.tools.push(definition("never_registered"));
        Box::pin(async move { Ok(ProviderRoundPlan::Proceed { request }) })
    }
}

#[tokio::test]
async fn planner_limits_what_each_round_runs() {
    for path in PATHS {
        let runs = Runs::default();
        let builder = agent(&runs).provider_round_planner(Arc::new(DropLeftOutAfterFirstRound));
        let provider = ScriptedProvider::new([
            call_both(),
            call_both(),
            ScriptedProviderTurn::complete_text(ANSWER),
        ]);
        let probe = provider.probe();
        drive(path, builder, provider).await;

        assert_eq!(probe.requests().len(), 3, "{path:?}");
        assert_eq!(offered(&probe, 0), ["allowed", "left_out"], "{path:?}");
        assert_eq!(offered(&probe, 1), ["allowed"], "{path:?}");
        let errors: Vec<_> = results(&probe, 2)
            .into_iter()
            .map(|(_, is_error)| is_error)
            .collect();
        assert_eq!(errors, [false, false, false, true], "{path:?}");
        assert_eq!(runs.allowed.load(Ordering::SeqCst), 2, "{path:?}");
        assert_eq!(runs.left_out.load(Ordering::SeqCst), 1, "{path:?}");
    }
}

/// Fails the first attempt with an offer of both tools, then retries without `left_out`.
struct RetryWithoutLeftOut;

impl ProviderRoundPlanner for RetryWithoutLeftOut {
    fn plan_round<'a>(
        &'a self,
        context: ProviderRoundPlanContext<'a>,
    ) -> RuntimeFuture<'a, ProviderRoundPlan> {
        let mut request = context.proposed_request.clone();
        let retry = context.attempt > 0;
        Box::pin(async move {
            Ok(if retry {
                request.tools.retain(|tool| tool.name != "left_out");
                ProviderRoundPlan::RetryAfter {
                    request,
                    delay: Duration::ZERO,
                }
            } else {
                ProviderRoundPlan::Proceed { request }
            })
        })
    }
}

#[tokio::test]
async fn calls_resolve_against_the_attempt_that_made_them() {
    for path in PATHS {
        let runs = Runs::default();
        let builder = agent(&runs).provider_round_planner(Arc::new(RetryWithoutLeftOut));
        let provider = ScriptedProvider::new([
            ScriptedProviderTurn::start_error(ProviderError {
                code: "busy".to_owned(),
                category: ProviderErrorCategory::Overloaded,
                message: "busy".to_owned(),
                retryable: true,
                provider_message: None,
                failure: None,
                request_id: None,
                diagnostic_context: Default::default(),
                sources: Default::default(),
                retry: None,
            }),
            call_both(),
            ScriptedProviderTurn::complete_text(ANSWER),
        ]);
        drive(path, builder, provider).await;
        assert_eq!(runs.allowed.load(Ordering::SeqCst), 1, "{path:?}");
        assert_eq!(runs.left_out.load(Ordering::SeqCst), 0, "{path:?}");
    }
}

/// Check that direct calls run `allowed` and refuse `left_out`.
async fn assert_direct_calls_run_only_allowed(
    configure: impl FnOnce(AgentBuilder) -> AgentBuilder,
) {
    let runs = Runs::default();
    let agent = configure(agent(&runs)).build();
    let output = agent
        .execute_tool_batch(&[call("left_out"), call("allowed")])
        .await
        .expect("the batch itself runs");
    assert!(matches!(
        &output.results[0],
        Err(RuntimeError::ToolNotFound(name)) if name == "left_out"
    ));
    assert!(output.results[1].is_ok());
    assert!(matches!(
        agent.execute_tool_call(&call("left_out")).await,
        Err(BcodeError::Runtime(RuntimeError::ToolNotFound(_)))
    ));
    assert_eq!(runs.allowed.load(Ordering::SeqCst), 1);
    assert_eq!(runs.left_out.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn direct_execution_refuses_a_tool_that_the_agent_does_not_enable() {
    assert_direct_calls_run_only_allowed(|agent| agent.restrict_tools(["allowed"])).await;
    for profile in profiles() {
        assert_direct_calls_run_only_allowed(|agent| with_profile(agent, profile)).await;
    }
}
