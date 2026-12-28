use bcode_model::{MessageRole, ProviderOutputEvent, ProviderTurnEvent};

use super::*;

fn definition(name: &str, description: &str) -> ToolDefinition {
    ToolDefinition {
        name: name.to_owned(),
        description: description.to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
            "additionalProperties": false
        }),
    }
}

fn definitions() -> Vec<ToolDefinition> {
    vec![
        definition("worktree.create", "Create a git worktree for a branch"),
        definition("worktree.list", "List the worktrees of a repository"),
        definition("shell.run", "Run a command"),
        definition("filesystem.stat", "Read the size and times of a file"),
        definition("web.fetch", "Fetch a page"),
    ]
}

fn names_of(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn split(tools: Vec<ToolDefinition>) -> (Vec<ToolDefinition>, OnDemandTools) {
    let (sent, held) = OnDemandTools::split(
        tools,
        &names_of(&["shell.run"]),
        &["web".to_owned(), "worktree".to_owned()],
        16_000,
    );
    (sent, held.expect("some tools are held back"))
}

fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: "call".to_owned(),
        name: name.to_owned(),
        arguments,
    }
}

fn envelope(name: &str, arguments: &Value) -> ToolCall {
    call(CALL_TOOL, json!({"name": name, "arguments": arguments}))
}

fn find(tools: &OnDemandTools, arguments: Value) -> ToolInvocationResponse {
    tools.answer(&call(FIND_TOOL, arguments), &BTreeSet::new())
}

#[test]
fn what_is_sent_does_not_depend_on_the_order_or_on_held_back_tools() {
    let (sent, tools) = split(definitions());
    let mut fewer = definitions();
    fewer.reverse();
    fewer.retain(|tool| tool.name != "web.fetch");
    let (again, _) = split(fewer);

    assert_eq!(sent, again);
    let sent = sent.iter().map(|tool| tool.name.as_str());
    assert_eq!(
        sent.collect::<Vec<_>>(),
        ["shell.run", FIND_TOOL, CALL_TOOL]
    );
    assert!(tools.runs(&call("web.fetch", json!({}))));
    assert!(tools.runs(&call("shell.run", json!({}))));
    assert!(!tools.runs(&call("git.push", json!({}))));
}

#[test]
fn nothing_is_held_back_when_every_tool_is_always_sent() {
    let always = names_of(&["shell.run", "web.fetch"]);
    let tools = vec![definition("web.fetch", ""), definition("shell.run", "")];
    let (sent, held) = OnDemandTools::split(tools, &always, &[], 16_000);
    let sent = sent.iter().map(|tool| tool.name.as_str());
    assert_eq!(sent.collect::<Vec<_>>(), ["shell.run", "web.fetch"]);
    assert!(held.is_none());
}

#[test]
fn a_plugin_cannot_take_the_names_of_the_host_tools() {
    let mut tools = definitions();
    tools.push(definition(FIND_TOOL, "not the host's"));
    tools.push(definition(CALL_TOOL, "not the host's"));
    let (sent, _) = split(tools);
    assert_eq!(sent, split(definitions()).0);
}

#[test]
fn an_envelope_comes_off_and_goes_back_on() {
    let (_, tools) = split(definitions());
    let arguments = json!({"path": "a", "nested": {"b": [1, null]}});
    let real = tools.open(envelope("worktree.create", &arguments));
    assert_eq!(real, call("worktree.create", arguments.clone()));

    let mut messages = [ModelMessage {
        role: MessageRole::Assistant,
        content: [
            real,
            call("shell.run", json!({"command": "ls"})),
            call(FIND_TOOL, json!({"query": "x"})),
            // A tool that is gone, or was called in the mode `eager`.
            call("gone.tool", json!({})),
        ]
        .map(|call| ContentBlock::ToolCall { call })
        .into(),
    }];
    tools.enclose(&mut messages);
    let calls = messages[0].content.iter().map(|block| match block {
        ContentBlock::ToolCall { call } => call.clone(),
        other => panic!("unexpected {other:?}"),
    });
    assert_eq!(
        calls.collect::<Vec<_>>(),
        [
            envelope("worktree.create", &arguments),
            call("shell.run", json!({"command": "ls"})),
            call(FIND_TOOL, json!({"query": "x"})),
            envelope("gone.tool", &json!({})),
        ]
    );
}

#[test]
fn names_that_differ_only_in_punctuation_mean_the_only_such_tool() {
    let mut tools = definitions();
    tools.push(definition("a.b_c", ""));
    tools.push(definition("a_b.c", ""));
    let (_, tools) = split(tools);
    let opened = |name: &str| tools.open(envelope(name, &json!({}))).name;
    assert_eq!(opened("worktree_create"), "worktree.create");
    assert_eq!(opened("shell_run"), "shell.run");
    assert_eq!(opened("a_b_c"), "a_b_c", "two tools could be meant");
}

#[test]
fn arguments_may_be_text_or_beside_the_name() {
    let (_, tools) = split(definitions());
    let wanted = call("web.fetch", json!({"path": "a"}));
    for arguments in [
        json!({"name": "web.fetch", "arguments": "{\"path\": \"a\"}"}),
        json!({"name": "web.fetch", "path": "a"}),
    ] {
        assert_eq!(tools.open(call(CALL_TOOL, arguments)), wanted);
    }
}

#[test]
fn an_envelope_without_a_name_or_an_object_calls_nothing_and_says_how() {
    let (_, tools) = split(definitions());
    for arguments in [
        json!({"arguments": {"path": "a"}}),
        json!({"name": "web.fetch", "arguments": [1]}),
        json!({"name": "web.fetch", "arguments": "not json"}),
        json!({"name": "web.fetch", "arguments": {}, "path": "a"}),
        json!("web.fetch"),
    ] {
        let opened = tools.open(call(CALL_TOOL, arguments.clone()));
        assert_eq!(opened, call(CALL_TOOL, arguments));
        assert!(!tools.runs(&opened));
        let answer = tools.answer(&opened, &BTreeSet::new());
        assert!(answer.is_error);
        assert!(answer.output.contains("Nothing was called"));
    }
}

#[test]
fn a_search_returns_definitions_and_names_further_matches() {
    let (_, tools) = split(definitions());
    let answer = find(&tools, json!({"query": "worktrees", "limit": 1}));
    assert!(!answer.is_error);
    let (found, further) = answer
        .output
        .split_once("Further matches")
        .expect("there are further matches");
    assert_eq!(found.matches("input_schema").count(), 1);
    assert!(further.contains("worktree."));
    assert!(!further.contains("input_schema"));
    assert!(!answer.output.contains("web.fetch"));
}

#[test]
fn an_exact_name_is_the_first_match() {
    let mut all = definitions();
    all.push(definition("list", "worktree worktree list worktree list"));
    let (_, tools) = split(all);
    let matches = tools.search("worktree.list", &BTreeSet::new());
    assert_eq!(matches[0].name, "worktree.list");
}

#[test]
fn an_empty_query_lists_all_names_and_no_match_names_the_groups() {
    let (_, tools) = split(definitions());
    let all = find(&tools, json!({"query": ""})).output;
    for name in [
        "filesystem.stat",
        "web.fetch",
        "worktree.create",
        "worktree.list",
    ] {
        assert!(all.contains(name));
    }
    let none = find(&tools, json!({"query": "xylophone"}));
    assert!(!none.is_error);
    assert!(none.output.contains("filesystem, web, worktree"));
    assert!(find(&tools, json!({"q": "worktree"})).is_error);
}

#[test]
fn a_search_never_names_a_denied_tool() {
    let (_, tools) = split(definitions());
    let denied = names_of(&["worktree.create", "worktree.list"]);
    for query in ["worktree", "worktree.create", "", "xylophone"] {
        let answer = tools.answer(&call(FIND_TOOL, json!({"query": query})), &denied);
        assert!(!answer.output.contains("worktree"), "{}", answer.output);
    }
    let answer = tools.answer(&call("worktree.creat", json!({})), &denied);
    assert!(!answer.output.contains("worktree.create"));
}

#[test]
fn a_search_result_keeps_its_bound_and_names_what_is_left_out() {
    let mut all = definitions();
    for index in 0..10 {
        let description = "big ".repeat(500);
        all.push(definition(&format!("big.tool{index}"), &description));
    }
    let (_, tools) = split(all);
    let answer = find(&tools, json!({"query": "big", "limit": 10})).output;
    assert!(answer.len() <= 16_000, "{}", answer.len());
    let definitions = answer.matches("\"input_schema\"").count();
    assert!((5..10).contains(&definitions));
    for index in 0..10 {
        assert!(answer.contains(&format!("big.tool{index}")));
    }
}

#[test]
fn a_definition_that_fits_is_shown_to_a_search_for_its_name() {
    for size in [15_000, 15_600, 15_700, 15_800, 16_000] {
        let mut all = definitions();
        all.push(definition("huge.tool", &"h".repeat(size)));
        let shown = fits(all.last().expect("a tool"), 16_000);
        let (_, tools) = split(all);
        let one = find(&tools, json!({"query": "huge.tool"})).output;
        assert!(one.len() <= 16_000);
        assert_eq!(one.contains("\"input_schema\""), shown, "{size}");
    }
}

#[test]
fn an_unknown_name_gets_similar_names_without_definitions() {
    let (_, tools) = split(definitions());
    let answer = tools.answer(&call("worktree.make", json!({})), &BTreeSet::new());
    assert!(answer.is_error);
    assert!(answer.output.contains("worktree.create"));
    assert!(answer.output.contains(FIND_TOOL));
    assert!(!answer.output.contains("input_schema"));
}

#[test]
fn wrong_arguments_of_a_held_back_tool_are_answered_with_its_schema() {
    let (_, tools) = split(definitions());
    let failed = || {
        Err(RuntimeError::ToolPreparation {
            tool_name: "any".to_owned(),
            message: "no".to_owned(),
        })
    };
    let explained = |call: &ToolCall| {
        let mut result = failed();
        tools.explain_failure(call, &mut result);
        result.expect_err("still an error").to_string()
    };
    let wrong = explained(&call("web.fetch", json!({"url": "a"})));
    assert!(wrong.contains("\"required\":[\"path\"]"), "{wrong}");
    // The arguments are fine, or the model has the definition.
    for call in [
        call("web.fetch", json!({"path": "a"})),
        call("shell.run", json!({"url": "a"})),
    ] {
        assert_eq!(explained(&call), failed().expect_err("error").to_string());
    }
}

#[test]
fn results_keep_the_order_of_the_calls() {
    let (_, tools) = split(definitions());
    let calls = [
        call(FIND_TOOL, json!({"query": "worktree"})),
        call("web.fetch", json!({"path": "a"})),
        call("worktree.make", json!({})),
        call("shell.run", json!({"path": "a"})),
    ];
    let host = || Some(Ok(crate::tool_error("host")));
    let batch = || AnsweredBatch {
        tools: Some(&tools),
        answers: vec![host(), None, host(), None],
    };
    assert_eq!(
        runnable(Some(&tools), &calls),
        [calls[1].clone(), calls[3].clone()]
    );
    assert_eq!(runnable(None, &calls), calls);

    let ran = |texts: &[&str], settlement| ToolBatchExecutionOutput {
        results: texts
            .iter()
            .map(|text| Ok(output(&calls[1], crate::tool_error(*text))))
            .collect(),
        settlement,
    };
    let texts = |batch: &ToolBatchExecutionOutput| {
        batch
            .results
            .iter()
            .map(|result| result.as_ref().expect("result").invocation.output.clone())
            .collect::<Vec<_>>()
    };
    let settled = ToolCallSettlement::Settled;
    let all = batch().complete(&calls, ran(&["one", "two"], vec![settled]));
    assert_eq!(texts(&all), ["host", "one", "host", "two"]);
    assert_eq!(
        all.settlement,
        [
            ToolCallSettlement::NeverDispatched,
            settled,
            ToolCallSettlement::NeverDispatched,
            // Its proof is missing.
            ToolCallSettlement::Unresolved,
        ]
    );
    let ended_early = batch().complete(&calls, ran(&["one"], vec![settled]));
    assert_eq!(texts(&ended_early), ["host", "one", "host"]);
}

#[test]
fn groups_stay_the_same_while_plugins_come_and_go() {
    let pinned = PinnedGroups::default();
    let session = SessionId::new();
    let get = |owner: &str, complete, names: &[&str]| {
        pinned.get(session, owner, complete, names.iter().copied())
    };
    assert_eq!(get("build", false, &["web.fetch"]), ["web"]);
    let all = ["web.fetch", "git.clone", "git.push"];
    assert_eq!(get("build", true, &all), ["git", "web"]);
    assert_eq!(get("build", true, &["web.fetch"]), ["git", "web"]);
    assert_eq!(get("plan", true, &["web.fetch"]), ["web"]);
    // Back to the first agent.
    assert_eq!(get("build", true, &["web.fetch"]), ["git", "web"]);
}

/// The events that replace a stream of `text` for one envelope in pieces of `size` characters.
fn stream(
    tools: &OnDemandTools,
    text: &str,
    size: usize,
    positioned: bool,
) -> Vec<ProviderTurnEvent> {
    let call_id = || "call".to_owned();
    let place = |event| ProviderTurnEvent::Output { position: 7, event };
    let mut events = vec![if positioned {
        place(ProviderOutputEvent::ToolCallStarted {
            call_id: call_id(),
            name: CALL_TOOL.to_owned(),
        })
    } else {
        ProviderTurnEvent::ToolCallStarted {
            call_id: call_id(),
            name: CALL_TOOL.to_owned(),
        }
    }];
    for piece in text.chars().collect::<Vec<_>>().chunks(size) {
        let delta = piece.iter().collect();
        events.push(if positioned {
            place(ProviderOutputEvent::ToolCallDelta {
                call_id: call_id(),
                delta,
            })
        } else {
            ProviderTurnEvent::ToolCallDelta {
                call_id: call_id(),
                delta,
            }
        });
    }
    if let Ok(arguments) = serde_json::from_str(text) {
        let call = call(CALL_TOOL, arguments);
        events.push(if positioned {
            place(ProviderOutputEvent::ToolCallFinished { call })
        } else {
            ProviderTurnEvent::ToolCallFinished { call }
        });
    }
    let mut streams = EnvelopeStreams::default();
    let opened = events
        .into_iter()
        .flat_map(|event| streams.open(tools, event))
        .collect::<Vec<_>>();
    let named = opened
        .iter()
        .any(|event| matches!(CallPart::of(event), Some(CallPart::Started(_))));
    assert_eq!(streams.unnamed().count(), usize::from(!named));
    opened
}

#[derive(Debug, PartialEq, Eq)]
enum CallPart {
    Started(String),
    Delta(String),
    Finished(ToolCall),
}

impl CallPart {
    fn of(event: &ProviderTurnEvent) -> Option<Self> {
        Some(match event.clone() {
            ProviderTurnEvent::ToolCallStarted { name, .. }
            | ProviderTurnEvent::Output {
                position: 7,
                event: ProviderOutputEvent::ToolCallStarted { name, .. },
            } => Self::Started(name),
            ProviderTurnEvent::ToolCallDelta { delta, .. }
            | ProviderTurnEvent::Output {
                position: 7,
                event: ProviderOutputEvent::ToolCallDelta { delta, .. },
            } => Self::Delta(delta),
            ProviderTurnEvent::ToolCallFinished { call }
            | ProviderTurnEvent::Output {
                position: 7,
                event: ProviderOutputEvent::ToolCallFinished { call },
            } => Self::Finished(call),
            _ => return None,
        })
    }
}

#[test]
fn a_streamed_envelope_looks_like_the_real_call_however_it_is_cut() {
    let (_, tools) = split(definitions());
    let arguments = r#"{"path": "a\"}{\\", "deep": {"name": "x", "arguments": [1, "é"]}}"#;
    let finished = call(
        "worktree.create",
        serde_json::from_str(arguments).expect("test arguments"),
    );
    for text in [
        format!(r#"{{"name": "worktree.create", "arguments": {arguments}}}"#),
        format!(r#"{{ "arguments" : {arguments}, "name":"worktree_create" }}"#),
    ] {
        for size in [1, 2, 3, 7, 1000] {
            for positioned in [false, true] {
                let parts = stream(&tools, &text, size, positioned)
                    .iter()
                    .map(|event| CallPart::of(event).expect("a part of the call"))
                    .collect::<Vec<_>>();
                assert_eq!(parts[0], CallPart::Started("worktree.create".to_owned()));
                assert_eq!(parts.last(), Some(&CallPart::Finished(finished.clone())));
                let deltas = parts[1..parts.len() - 1].iter().map(|part| match part {
                    CallPart::Delta(delta) => delta.as_str(),
                    other => panic!("unexpected {other:?}"),
                });
                assert_eq!(deltas.collect::<String>().trim(), arguments);
            }
        }
    }
}

#[test]
fn a_cut_off_envelope_is_unfinished_whether_it_named_its_tool_or_not() {
    let (_, tools) = split(definitions());
    assert_eq!(stream(&tools, r#"{"na"#, 2, true), []);
    let named = stream(&tools, r#"{"name":"web.fetch","argu"#, 2, true);
    assert_eq!(named.len(), 1);
}

#[test]
fn text_without_a_name_is_not_kept_back_forever() {
    let (_, tools) = split(definitions());
    let text = format!(r#"{{"arguments": {{"path": "{}"#, "a".repeat(20_000));
    let parts = stream(&tools, &text, 100, false);
    assert_eq!(
        CallPart::of(&parts[0]),
        Some(CallPart::Started(CALL_TOOL.to_owned()))
    );
    assert!(parts.len() > 100);
}

#[test]
fn other_events_and_calls_pass_unchanged() {
    let (_, tools) = split(definitions());
    let mut streams = EnvelopeStreams::default();
    for event in [
        ProviderTurnEvent::TextDelta {
            text: "hello".to_owned(),
        },
        ProviderTurnEvent::ToolCallStarted {
            call_id: "other".to_owned(),
            name: "shell.run".to_owned(),
        },
        ProviderTurnEvent::ToolCallFinished {
            call: call("shell.run", json!({"command": "ls"})),
        },
    ] {
        assert_eq!(streams.open(&tools, event.clone()), [event]);
    }
}
