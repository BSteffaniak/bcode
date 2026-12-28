//! Doing what the panel asks for.
//!
//! What only needs the machine goes over the connection to it. What changes a machine, and may take
//! minutes, runs `bcode machine` beside the panel, so that it is done and told as from a terminal
//! and goes on when the panel is closed.
use super::{
    talk,
    watch::Watch,
    work::{self, Work},
};
use crate::{
    setup::{self, quote},
    sizing,
};
use bcode_machine_models::Ability;
use bcode_machines_ui::{
    Cancel, Outcome, Progress,
    models::{
        Answer, Command, Direction, Disk, MachineKey, NewMachine, NewTask, QuestionAnswer,
        SessionKey,
    },
};
use serde_json::json;
use std::time::Duration;

/// How long an agent may take to accept an answer or a message.
const LIMIT: Duration = Duration::from_mins(2);

/// What is being done and with what, for people.
pub fn title(watch: &Watch, command: &Command) -> String {
    let with = match (command.machine(), command.clone().plain().0) {
        (Some(key), _) => watch.name(key).ok(),
        (None, Command::Create(new)) => Some(new.name),
        (None, Command::Revoke { name, .. }) => Some(name),
        (None, command) => command.provider().map(str::to_owned),
    };
    let with = with.map_or_else(String::new, |with| format!(" {with}"));
    format!("{}{with}", command.progress())
}

/// Do it until it is cancelled. Returns what came of it.
pub async fn carry_out(
    watch: &Watch,
    work: &Work,
    command: Command,
    progress: &Progress,
    cancel: Cancel,
) -> Result<Outcome, String> {
    let machine = command.machine().cloned();
    if let Some(machine) = &machine {
        watch.attend(machine);
    }
    let done = if lasts(&command) {
        lasting(watch, work, &command, progress, cancel).await
    } else {
        tokio::select! {
            done = short(watch, command) => done.map(|text| Outcome { text, session: None }),
            () = cancel.told() => Err(work::CANCELLED.to_owned()),
        }
    };
    if let Some(machine) = &machine {
        watch.attend(machine);
    }
    // Also after a failure, which may have come late.
    watch.look_again();
    done
}

/// Whether a program does it, which goes on without the panel.
const fn lasts(command: &Command) -> bool {
    !matches!(
        command,
        Command::Answer { .. }
            | Command::Message { .. }
            | Command::Interrupt { .. }
            | Command::Check { .. }
            | Command::SignOut { .. }
    )
}

async fn lasting(
    watch: &Watch,
    work: &Work,
    command: &Command,
    progress: &Progress,
    cancel: Cancel,
) -> Result<Outcome, String> {
    let called = command.machine().map(|key| watch.called(key)).transpose()?;
    let (mut words, input) = arguments(command, called.as_ref().map_or("", |one| &one.name))?;
    // It may have been replaced since the panel showed it.
    words.splice(0..0, called.map(|one| one.only));
    // The others have only done what was asked for.
    let (command, _) = command.clone().plain();
    let starts = matches!(command, Command::Create(_) | Command::Task { .. });
    let tells = starts
        || matches!(
            command,
            Command::Own { .. } | Command::GoOn { .. } | Command::Revoke { .. }
        );
    let told = work::run(program(&words)?, &input, tells, work, progress, cancel).await?;
    if matches!(command, Command::Revoke { .. }) {
        // It names the machines that still have a copy, and is shown whole.
        let text = talk::plain(&told).trim().to_owned();
        return Ok(Outcome {
            text: Some(text).filter(|told| !told.is_empty()),
            session: None,
        });
    }
    if starts {
        return Ok(Outcome {
            text: None,
            session: begun(&told),
        });
    }
    Ok(Outcome {
        text: said(&own_words(watch, &command, &told)),
        session: None,
    })
}

async fn short(watch: &Watch, command: Command) -> Result<Option<String>, String> {
    match command {
        Command::Answer {
            session,
            ask,
            answer,
        } if ask.starts_with(sizing::ASK) => {
            let way = watch.way(&session.machine).await?;
            let agrees = match answer {
                Answer::Allow { .. } => true,
                Answer::Deny => false,
                Answer::Questions { .. } => return Err("this is allowed or denied".to_owned()),
            };
            let provider = way.provider().await?;
            let said = sizing::answer(
                provider,
                &way.machine,
                &ask,
                agrees,
                false,
                crate::cli::now(),
            )?;
            // The background sees to it.
            crate::carry::wake();
            Ok(Some(said))
        }
        Command::Answer {
            session,
            ask,
            answer,
        } => {
            let (command, input) = answer_command(&ask, &answer);
            tell(watch, &session.machine, &command, &input).await
        }
        Command::Message { session, text } => {
            let id = id(&session)?;
            tell(
                watch,
                &session.machine,
                &format!("bcode send {id} --stdin"),
                &text,
            )
            .await
        }
        Command::Interrupt { session } => {
            let id = id(&session)?;
            tell(watch, &session.machine, &format!("bcode cancel {id}"), "").await
        }
        Command::Check { provider } => {
            let providers = watch.providers().await?;
            let check = providers.named(&provider).await?.check().await?;
            if check.problems.is_empty() {
                let account = check.account.as_deref().and_then(said);
                Ok(account.map(|account| format!("everything works, signed in: {account}")))
            } else {
                Err(talk::brief(&check.problems.join("; "), 400))
            }
        }
        Command::SignOut { provider } => {
            let providers = watch.providers().await?;
            let provider = providers.named(&provider).await?;
            // The panel always asks before.
            provider.agree(Ability::SignOut);
            let note = provider.sign_out().await;
            // It is asked anew whether it can be used.
            watch.renew();
            let note = note?.as_deref().and_then(said);
            Ok(note.map(|note| format!("signed out. {note}")))
        }
        _ => Err("this is not done here".to_owned()),
    }
}

/// What a command told, without whom it is about, which the panel shows anyway.
fn own_words(watch: &Watch, command: &Command, told: &str) -> String {
    let whose = watch.read(|seen| {
        if let Some(key) = command.machine() {
            return Some(seen.machines.get(key)?.machine.name.clone());
        }
        let mut providers = seen.providers.iter();
        let provider = providers.find(|one| command.provider() == Some(&one.info.provider_id));
        provider.map(|one| one.info.display_name.clone())
    });
    let whose = whose.map_or_else(String::new, |whose| format!("{whose}: "));
    let lines = told.lines();
    let lines: Vec<_> = lines
        .map(|line| line.strip_prefix(&*whose).unwrap_or(line))
        .collect();
    lines.join(" ")
}

/// The session that has the task, from the command that a start prints to look at it. Where that
/// command would get no terminal, the session is on a line of its own.
fn begun(told: &str) -> Option<String> {
    let mut lines = told.lines().rev();
    let session = lines.find_map(|line| {
        let line = line
            .strip_prefix("bcode machine open ")
            .map_or(line, |open| {
                open.rsplit_once(" --session ")
                    .map_or("", |(_, session)| session)
            });
        line.trim().parse::<bcode_session_models::SessionId>().ok()
    })?;
    Some(session.to_string())
}

/// What a provider says about the result, when it says something.
fn said(message: &str) -> Option<String> {
    Some(talk::brief(message, 400)).filter(|message| !message.is_empty())
}

fn id(session: &SessionKey) -> Result<bcode_session_models::SessionId, String> {
    (session.session.parse()).map_err(|_| format!("{} is no session", session.session))
}

/// The command on the machine that gives an answer, and its input.
fn answer_command(ask: &str, answer: &Answer) -> (String, String) {
    let ask = quote(ask);
    let command = match answer {
        Answer::Allow { remember: false } => format!("bcode permission approve {ask}"),
        Answer::Allow { remember: true } => format!("bcode permission approve {ask} --remember"),
        Answer::Deny => format!("bcode permission deny {ask}"),
        Answer::Questions { answers } => {
            let answers: Vec<_> = answers.iter().enumerate().map(one_answer).collect();
            let payload = json!({"status": "answered", "questions": answers});
            let command = format!("bcode interaction respond {ask} --payload -");
            return (command, payload.to_string());
        }
    };
    (command, String::new())
}

fn one_answer((index, answer): (usize, &QuestionAnswer)) -> serde_json::Value {
    json!({"question_index": index, "selected": answer.chosen, "custom": answer.text})
}

/// What a command on a machine prints, so that its reason to fail is told here.
fn told(command: &str) -> String {
    format!(
        "if out=$({command} 2>&1); then echo '@told ok'; else \
         printf '@told %s\\n' \"$(printf '%s' \"$out\" | tail -n 3 | tr '\\n' ' ')\"; fi"
    )
}

async fn tell(
    watch: &Watch,
    machine: &MachineKey,
    command: &str,
    input: &str,
) -> Result<Option<String>, String> {
    let command = setup::login(&told(command));
    let way = watch.way(machine).await?;
    let answer = setup::remote(
        way.provider().await?,
        &way.machine,
        &command,
        input.as_bytes(),
    );
    let output = tokio::time::timeout(LIMIT, answer)
        .await
        .map_err(|_| "it did not answer. Look at the session before you try again".to_owned())??;
    let told = output.lines().find_map(|line| line.strip_prefix("@told "));
    match told {
        Some("ok") => Ok(None),
        Some(reason) => {
            let reason = talk::brief(reason, 400);
            Err(reason.strip_prefix("error: ").unwrap_or(&reason).to_owned())
        }
        None => Err("the machine did not tell whether that worked".to_owned()),
    }
}

/// The arguments of `bcode machine` that do this, and its input. `name` is the machine's, with its
/// provider.
fn arguments(command: &Command, name: &str) -> Result<(Vec<String>, String), String> {
    let mut input = String::new();
    let hours = |hours: &f64| option("hours", &hours.to_string());
    let words = match command {
        Command::Agreed { to, only } => {
            let (mut words, input) = arguments(to, name)?;
            // Without it, a command refuses when something is lost that nobody agreed to.
            let (option, input) = only.as_ref().map_or(("--yes", input), |paths| {
                let lines = paths.iter().flat_map(|path| [path, "\n"]);
                ("--agreed", lines.collect())
            });
            let names = words.iter().position(|word| word == "--");
            words.insert(names.unwrap_or(words.len()), option.to_owned());
            return Ok((words, input));
        }
        Command::Create(new) => return Ok(create(new)),
        Command::Own {
            provider,
            action,
            arguments,
            ..
        } => {
            let words = [
                "action".to_owned(),
                option("provider", provider),
                "--".to_owned(),
                action.clone(),
            ];
            let machine = (!name.is_empty()).then(|| name.to_owned());
            let given = arguments.iter().map(|(id, value)| format!("{id}={value}"));
            return Ok((
                words.into_iter().chain(machine).chain(given).collect(),
                input,
            ));
        }
        Command::Task { task, .. } => {
            input.clone_from(&task.text);
            let mut words = vec!["task".to_owned(), "--file=-".to_owned()];
            words.extend(agent(task));
            words
        }
        Command::Extend { hours: time, .. } => vec!["extend".to_owned(), hours(time)],
        Command::Start { hours: time, .. } => {
            let mut words = vec!["start".to_owned()];
            words.extend(time.as_ref().map(hours));
            words
        }
        Command::Stop { agreed, .. } => {
            let mut words = vec!["stop".to_owned()];
            // Otherwise it refuses when something would be lost that the panel did not know of.
            words.extend(agreed.then(|| "--yes".to_owned()));
            words
        }
        Command::GoOn { .. } => vec!["go-on".to_owned()],
        Command::Sync { .. } => vec!["sync".to_owned()],
        Command::Apply { layers, .. } => {
            let mut words = vec!["apply".to_owned()];
            words.extend(layers.iter().map(|layer| option("with", layer)));
            words
        }
        Command::Rename { name: new, .. } => {
            return Ok((
                ["rename", "--", name, new].map(str::to_owned).to_vec(),
                input,
            ));
        }
        Command::SaveSnapshot { name: kept, .. } => {
            let words = ["snapshot", "save", "--", name, kept];
            return Ok((words.map(str::to_owned).to_vec(), input));
        }
        Command::DeleteSnapshot {
            provider,
            name: kept,
        } => {
            let words = ["snapshot", "delete", "--yes"].map(str::to_owned).to_vec();
            return Ok((named(words, &format!("{provider}/{kept}")), input));
        }
        // The panel always asks before.
        Command::Revoke {
            fingerprint, done, ..
        } => {
            let words = ["credentials", "revoke", "--yes"];
            let mut words = words.map(str::to_owned).to_vec();
            words.extend(done.then(|| "--done".to_owned()));
            return Ok((named(words, fingerprint), input));
        }
        Command::Copy {
            direction,
            from,
            to,
            ..
        } => {
            let there = |path: &str| format!("{name}:{path}");
            let (from, to) = match direction {
                Direction::There => (here(from)?, there(to)),
                Direction::Here => (there(from), here(to)?),
            };
            return Ok((vec!["copy".to_owned(), "--".to_owned(), from, to], input));
        }
        // Whoever asked for these was told what is lost.
        Command::Recover { .. } => vec!["recover".to_owned(), "--yes".to_owned()],
        Command::Delete { .. } => vec!["delete".to_owned(), "--yes".to_owned()],
        _ => return Err("this is not done here".to_owned()),
    };
    Ok((named(words, name), input))
}

/// A path on this computer, written so that it is not taken for one on a machine.
pub fn here(path: &str) -> Result<String, String> {
    let path = match (path.strip_prefix('~'), std::env::home_dir()) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => {
            format!("{}{rest}", home.display())
        }
        _ => path.to_owned(),
    };
    let path = std::path::Path::new(if path.is_empty() { "." } else { &path });
    let path = std::path::absolute(path).map_err(|error| error.to_string())?;
    let told = "the path here is no text";
    path.into_os_string()
        .into_string()
        .map_err(|_| told.to_owned())
}

fn named(mut words: Vec<String>, name: &str) -> Vec<String> {
    words.extend(["--".to_owned(), name.to_owned()]);
    words
}

fn option(name: &str, value: &str) -> String {
    format!("--{name}={value}")
}

fn agent(task: &NewTask) -> impl Iterator<Item = String> {
    [
        ("harness", &task.harness),
        ("model", &task.model),
        ("directory", &task.directory),
    ]
    .into_iter()
    .filter_map(|(name, value)| Some(option(name, value.as_ref()?)))
}

fn create(new: &NewMachine) -> (Vec<String>, String) {
    let mut words = vec!["create".to_owned()];
    let given = [
        ("profile", &new.profile),
        // What the settings say of places there goes on to hold.
        ("at-provider", &new.provider),
        ("size", &new.size),
        ("project", &new.place),
    ];
    for (name, value) in given {
        words.extend(value.as_ref().map(|value| option(name, value)));
    }
    words.extend(new.disk.as_ref().map(|disk| match disk {
        Disk::Machine(name) => option("copy-of", name),
        Disk::Snapshot(name) => option("snapshot", name),
    }));
    words.extend(new.hours.map(|hours| option("hours", &hours.to_string())));
    let mut input = String::new();
    if let Some(task) = &new.task {
        words.push("--task-file=-".to_owned());
        words.extend(agent(task));
        input.clone_from(&task.text);
    }
    (named(words, &new.name), input)
}

/// `bcode machine` with these arguments, which asks nobody anything: the panel has the terminal.
fn program(arguments: &[String]) -> Result<tokio::process::Command, String> {
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut command = tokio::process::Command::new(program);
    command
        .arg("machine")
        .args(arguments)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env("SSH_ASKPASS", "false")
        .env("GIT_TERMINAL_PROMPT", "0");
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> MachineKey {
        MachineKey {
            provider: "some".to_owned(),
            id: "1".to_owned(),
        }
    }

    #[test]
    fn the_session_is_found_in_what_a_start_prints() {
        let session = bcode_session_models::SessionId::new().to_string();
        let open = format!("bcode machine open web --session {session}");
        assert_eq!(begun(&format!("web\n{open}\n")), Some(session.clone()));
        assert_eq!(begun(&format!("web\n{session}\n")), Some(session.clone()));
        assert_eq!(begun(&format!("{open}\nsomething after it")), Some(session));
        for told in [
            "",
            "web\n",
            "bcode machine open web",
            "bcode machine open web --session x",
        ] {
            assert_eq!(begun(told), None, "{told}");
        }
    }

    #[test]
    fn a_credential_is_revoked_after_the_panel_asked() {
        let command = Command::Revoke {
            fingerprint: "a1b2".to_owned(),
            name: "Token".to_owned(),
            done: true,
        };
        let (words, _) = arguments(&command, "").expect("words");
        assert_eq!(words.join(" "), "credentials revoke --yes --done -- a1b2");
        assert!(crate::cli::is_understood(&words));
        let replace = ["credentials", "replace", crate::credentials::THEN_WAIT];
        let words = named(replace.map(str::to_owned).to_vec(), "claude");
        assert!(crate::cli::is_understood(&words));
    }

    #[test]
    fn what_was_entered_is_never_taken_for_an_option() {
        let task = NewTask {
            text: "--discard".to_owned(),
            model: Some("-large".to_owned()),
            ..NewTask::default()
        };
        let command = Command::Task {
            machine: key(),
            task: task.clone(),
        };
        assert_eq!(
            arguments(&command, "some/web"),
            Ok((
                ["task", "--file=-", "--model=-large", "--", "some/web"]
                    .map(str::to_owned)
                    .to_vec(),
                "--discard".to_owned()
            ))
        );
        let new = NewMachine {
            name: "web".to_owned(),
            hours: Some(1.5),
            provider: Some("some".to_owned()),
            place: Some("there".to_owned()),
            task: Some(task),
            ..NewMachine::default()
        };
        let (words, input) = create(&new);
        assert_eq!(
            words.join(" "),
            "create --at-provider=some --project=there --hours=1.5 --task-file=- --model=-large -- web"
        );
        assert_eq!(input, "--discard");
        for words in [
            words,
            vec!["delete".into(), "--yes".into(), "--".into(), "a/b".into()],
        ] {
            assert!(crate::cli::is_understood(&words), "{words:?}");
        }
    }

    #[test]
    fn what_a_provider_declares_is_done_with_the_commands_for_it() {
        let of = |command: &Command| {
            let (words, _) = arguments(command, "some/web").expect("arguments");
            assert!(crate::cli::is_understood(&words), "{words:?}");
            words.join(" ")
        };
        let machine = key();
        let name = "new".to_owned();
        let copy = |direction, from: &str, to: &str| Command::Copy {
            machine: key(),
            direction,
            from: from.to_owned(),
            to: to.to_owned(),
        };
        assert_eq!(
            of(&Command::Rename {
                machine: key(),
                name: name.clone()
            }),
            "rename -- some/web new"
        );
        assert_eq!(
            of(&Command::Recover { machine: key() }),
            "recover --yes -- some/web"
        );
        assert_eq!(of(&Command::GoOn { machine: key() }), "go-on -- some/web");
        assert_eq!(
            of(&Command::SaveSnapshot { machine, name }),
            "snapshot save -- some/web new"
        );
        assert_eq!(
            of(&Command::DeleteSnapshot {
                provider: "some".to_owned(),
                name: "old".to_owned()
            }),
            "snapshot delete --yes -- some/old"
        );
        let own = |machine| Command::Own {
            provider: "some".to_owned(),
            machine,
            action: "warm-up".to_owned(),
            arguments: [("to".to_owned(), "-1 or more".to_owned())].into(),
        };
        let (words, _) = arguments(&own(Some(key())).agreed(), "some/web").expect("arguments");
        assert!(crate::cli::is_understood(&words), "{words:?}");
        assert_eq!(
            words.join(" "),
            "action --provider=some --yes -- warm-up some/web to=-1 or more"
        );
        let (words, _) = arguments(&own(None), "").expect("arguments");
        assert!(crate::cli::is_understood(&words), "{words:?}");
        assert_eq!(
            words.join(" "),
            "action --provider=some -- warm-up to=-1 or more"
        );
        // Every command that a provider may declare to lose something takes the agreement.
        let hours = 1.0;
        for command in [
            Command::Extend {
                machine: key(),
                hours,
            },
            Command::Start {
                machine: key(),
                hours: Some(hours),
            },
            Command::Rename {
                machine: key(),
                name: "new".to_owned(),
            },
            Command::SaveSnapshot {
                machine: key(),
                name: "new".to_owned(),
            },
            Command::Create(NewMachine {
                name: "new".to_owned(),
                ..NewMachine::default()
            }),
        ] {
            assert!(!of(&command).contains("--yes"));
            assert!(of(&command.agreed()).contains(" --yes -- "));
        }
        // A name with a colon is on a machine, unless it is a whole path.
        assert_eq!(
            of(&copy(Direction::There, "/a:b/", "in/")),
            "copy -- /a:b/ some/web:in/"
        );
        assert_eq!(
            of(&copy(Direction::Here, "-out", "/to")),
            "copy -- some/web:-out /to"
        );
        let (words, _) = create(&NewMachine {
            name: "web".to_owned(),
            disk: Some(Disk::Snapshot("some/base".to_owned())),
            ..NewMachine::default()
        });
        assert_eq!(words.join(" "), "create --snapshot=some/base -- web");
        assert!(crate::cli::is_understood(&words));
    }

    #[test]
    fn who_agreed_to_some_files_did_not_agree_to_others() {
        let copy = Command::Copy {
            machine: key(),
            direction: Direction::There,
            from: "/a".to_owned(),
            to: "in/".to_owned(),
        };
        for command in [copy, Command::Sync { machine: key() }] {
            let paths = vec!["in/a b".to_owned(), "in/c".to_owned()];
            let (words, input) = arguments(&command.agreed_to(paths), "some/web").expect("words");
            assert!(crate::cli::is_understood(&words), "{words:?}");
            assert_eq!((&*words[1], &*input), ("--agreed", "in/a b\nin/c\n"));
        }
    }

    #[test]
    fn answers_are_given_as_bcode_takes_them() {
        let (command, input) = answer_command("it's", &Answer::Allow { remember: true });
        assert_eq!(command, r"bcode permission approve 'it'\''s' --remember");
        assert_eq!(input, "");
        let (_, input) = answer_command(
            "a",
            &Answer::Questions {
                answers: vec![QuestionAnswer {
                    chosen: vec!["SQLite".to_owned()],
                    text: None,
                }],
            },
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&input).expect("payload"),
            json!({"status": "answered", "questions": [
                {"question_index": 0, "selected": ["SQLite"], "custom": null}]})
        );
    }

    #[test]
    fn a_command_tells_there_whether_it_worked() {
        let run = |command: &str| {
            let output = std::process::Command::new("sh")
                .args(["-c", &told(command)])
                .output()
                .expect("shell");
            String::from_utf8(output.stdout).expect("text")
        };
        assert_eq!(run("true"), "@told ok\n");
        assert_eq!(
            run("sh -c 'echo a; echo \"error: b\" >&2; exit 1'"),
            "@told a error: b\n"
        );
    }
}
