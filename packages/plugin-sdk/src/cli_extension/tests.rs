use super::classify_contract::{Classification, CommandLine};
use super::invoke_contract::{Invocation, Outcome};
use super::*;
use crate::{StaticCliHostAction, StaticCliOutcome, StaticCliRegistration};
use bcode_process_state::{
    ConfigLoadOverrides, DaemonFormats, EnabledAuthProvider, HostProgram, PinnedExecutable,
    StateRoots,
};
use clap::{Arg, ArgAction, Command};

fn root() -> Command {
    Command::new("bcode")
        .arg(Arg::new("model").long("model"))
        .arg(
            Arg::new("context")
                .long("context")
                .global(true)
                .value_name("CONTEXT")
                .help("Select a context."),
        )
        .arg(
            Arg::new("state_root")
                .long("state-root")
                .global(true)
                .conflicts_with("state_profile"),
        )
        .arg(
            Arg::new("policy")
                .long("policy")
                .global(true)
                .value_name("POLICY")
                .value_parser(["ask", "allow"]),
        )
        .arg(Arg::new("state_profile").long("state-profile").global(true))
        .arg(
            Arg::new("disable_all_tools")
                .long("disable-all-tools")
                .visible_alias("no-tools")
                .global(true)
                .action(ArgAction::SetTrue),
        )
}

fn example() -> Command {
    Command::new("example")
        .about("An example")
        .alias("ex")
        .subcommand(
            Command::new("run")
                .arg(Arg::new("value").num_args(0..))
                // Among the options of the root in help.
                .args(["first", "second", "third"].map(|name| Arg::new(name).long(name))),
        )
        .subcommand(Command::new("fail"))
        .subcommand(Command::new("panic"))
}

fn registration() -> StaticCliRegistration {
    StaticCliRegistration {
        command: example,
        requires_daemon: |matches| matches.subcommand_name() == Some("run"),
        invoke: |matches| {
            Box::pin(async move {
                // What only a Tokio runtime gives.
                tokio::spawn(tokio::time::sleep(std::time::Duration::from_millis(1)))
                    .await
                    .map_err(|error| error.to_string())?;
                match matches.subcommand_name() {
                    Some("fail") => Err("no luck".to_owned()),
                    Some("panic") => panic!("as asked"),
                    _ => Ok(StaticCliOutcome {
                        host_action: Some(StaticCliHostAction::OpenTuiSurface {
                            surface_kind: "seen".to_owned(),
                            repo_path: bcode_process_state::read(|state| {
                                Some(state.state_location.as_ref()?.root.clone())
                            }),
                            options: std::collections::BTreeMap::new(),
                        }),
                        exit_code: 0,
                    }),
                }
            })
        },
        invoke_with_execution: None,
    }
}

fn line(words: &[&str]) -> CommandLine {
    CommandLine {
        program: OsStr::new("/usr/bin/bcode").into(),
        arguments: words.iter().map(|word| OsStr::new(word).into()).collect(),
        global_options: global_options(&root()),
    }
}

fn state() -> bcode_process_state::ProcessState {
    bcode_process_state::ProcessState {
        config_overrides: Some(ConfigLoadOverrides {
            exclusive_config_path: Some("/only.toml".into()),
            cli_config_toml: Some("token = 'hidden-value'".to_owned()),
            ..ConfigLoadOverrides::default()
        }),
        state_location: Some(StateRoots {
            root: "/state".into(),
            sessions_root: "/state/sessions".into(),
        }),
        host_private_env: ["SECRET_NAME".to_owned()].into(),
        enabled_auth_providers: Some(
            [(
                "example".to_owned(),
                EnabledAuthProvider {
                    plugin_id: "bcode.example".to_owned(),
                    contribution: serde_json::from_value(serde_json::json!({
                        "schema_version": 1,
                        "provider_id": "example",
                        "display_name": "Example",
                        "methods": [],
                    }))
                    .expect("contribution"),
                },
            )]
            .into(),
        ),
        host: Some(program()),
        pins_executable: true,
        pinned_executable: Some(PinnedExecutable {
            path: "/images/bcode".into(),
            digest: "00".to_owned(),
        }),
    }
}

fn program() -> HostProgram {
    HostProgram {
        artifact_id: "artifact".to_owned(),
        artifact_id_embedded: false,
        build_fingerprint: "fingerprint".to_owned(),
        formats: DaemonFormats {
            protocol: 1,
            session_events: 2,
            storage_writer: 3,
        },
    }
}

fn invocation(words: &[&str]) -> Invocation {
    Invocation {
        line: line(words),
        execution: None,
        state: crate::process_state::contract::State::of(state(), program()).expect("state"),
    }
}

/// Everything the program carries arrives, and nothing a person may not see is shown. A new
/// field of the state does not compile here until it is carried.
#[test]
fn the_process_state_crosses_its_frame() {
    let request = invoke_contract::client::InvokeRequest {
        invocation: invocation(&["example"]),
    };
    assert!(!format!("{request:?}").contains("hidden-value"));
    let frame = request_frame::<invoke_contract::client::InvokeEndpoint>(&request).unwrap();
    let decoded = decode_request_frame::<invoke_contract::client::InvokeEndpoint>(&frame).unwrap();
    let carried = bcode_process_state::ProcessState::try_from(decoded.invocation.state).unwrap();
    assert_eq!(carried, state());
}

#[test]
fn text_of_the_system_crosses_unchanged() {
    let plain = OsString::from("caf\u{e9}");
    assert_eq!(OsString::from(OsText::from(plain.as_os_str())), plain);
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        let raw = OsString::from_vec(vec![b'a', 0xff, b'b']);
        assert_eq!(OsString::from(OsText::from(raw.as_os_str())), raw);
    }
}

#[test]
fn options_of_the_program_after_the_command_come_back_as_words() {
    let classified = library::classify(
        line(&[
            "ex",
            "--no-tools",
            "run",
            "--context",
            "work",
            "--policy=ask",
            "--",
            "--context=data",
        ]),
        &[registration()],
    )
    .unwrap();
    let Classification::Runs {
        requires_daemon,
        admits_execution,
        global_options,
    } = classified
    else {
        panic!("it parses: {classified:?}");
    };
    assert!(requires_daemon);
    assert!(!admits_execution);
    let words = global_options.into_iter().map(OsString::from);
    assert_eq!(
        words.collect::<Vec<_>>(),
        ["--context=work", "--policy=ask", "--disable-all-tools"]
    );
}

#[test]
fn the_librarys_help_is_that_of_a_built_in_command() {
    let mut bundled = root().subcommand(example());
    let bundled = bundled
        .try_get_matches_from_mut(["bcode", "example", "run", "--help"])
        .unwrap_err();
    let mut library = Command::new("bcode")
        .args(global_options(&root()).iter().map(library::option))
        .subcommand(example());
    let library = library
        .try_get_matches_from_mut(["bcode", "example", "run", "--help"])
        .unwrap_err();
    assert_eq!(library.to_string(), bundled.to_string());
}

#[test]
fn non_admitting_commands_hide_execution_mode_options_but_still_parse_them() {
    let help = library::parse(line(&["example", "--help"]), &[registration()])
        .expect_err("help is answered")
        .to_string();
    assert!(!help.contains("--disable-all-tools"), "{help}");
    assert!(!help.contains("--no-tools"), "{help}");
    let classified =
        library::classify(line(&["ex", "run", "--no-tools"]), &[registration()]).unwrap();
    assert!(matches!(classified, Classification::Runs { .. }));
}

#[test]
fn the_parser_answers_help_and_mistakes() {
    for (words, expected) in [
        (&["example", "--help"][..], 0),
        (&["help", "example", "run"], 0),
        (&["example", "--unknown"], 2),
        (&["example", "--policy", "perhaps"], 2),
        (&["example", "--state-root", "a", "--state-profile", "b"], 2),
    ] {
        let answer = library::classify(line(words), &[registration()]).unwrap();
        assert_eq!(
            answer,
            Classification::Answered {
                exit_code: expected
            },
            "{words:?}"
        );
    }
}

#[tokio::test]
async fn a_command_runs_with_a_runtime_and_the_programs_state() {
    let ended = |words: &'static [&'static str]| async move {
        library::invoke(invocation(words), &[registration()])
            .await
            .unwrap()
    };
    assert_eq!(
        ended(&["example", "run"]).await,
        Outcome::Completed {
            exit_code: 0,
            host_action: Some(invoke_contract::HostAction::OpenTuiSurface {
                surface_kind: "seen".to_owned(),
                repo_path: Some(OsStr::new("/state").into()),
                options: std::collections::BTreeMap::new(),
            }),
        }
    );
    assert_eq!(
        ended(&["example", "fail"]).await,
        Outcome::Failed {
            message: "no luck".to_owned()
        }
    );
    assert_eq!(ended(&["example", "panic"]).await, Outcome::Panicked);
    assert!(bcode_process_state::snapshot().state_location.is_none());
}
