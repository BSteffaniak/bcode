//! Asking whether the plugins of the current repository may run, and the commands that answer it.
//!
//! What may load is decided in [`bcode_repository_plugins`]. This is the user's side of it.

use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal as _, Write};
use std::path::{Path, PathBuf};

use bcode_config::RepositoryPlugins as Policy;
use bcode_repository_plugins::{Answer, Candidate, PluginName, Repository, Standing};

use crate::{CliError, escape_controls, print_json, read_auth_input_line};

/// What a running Bcode does about an answer.
const RUNNING: &str = "A Bcode that runs already keeps the plugins it has. The next one you start \
                       here replaces an idle daemon, or tells you what keeps it.";

/// Whether this launch may ask the user, or only tells them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asks {
    /// It may, if it has a terminal.
    Yes,
    /// It ends at once.
    No,
    /// It is unattended, and its state is always new, so it has no answers.
    WithoutAnswers,
}

/// Whether the launch that `matches` describes could load plugins or start a daemon that does, and
/// whether it may ask about them. `None` when it does neither, or handles the answers itself.
pub fn concerns(matches: &clap::ArgMatches) -> Option<Asks> {
    let Some((name, command)) = matches.subcommand() else {
        return Some(Asks::Yes);
    };
    match (name, command.subcommand()) {
        ("artifact-id" | "update" | "settings" | "state", _)
        | ("plugin", Some(("approvals" | "approve" | "revoke", _))) => None,
        // The user named the directories to load from.
        ("plugin", Some((_, command)))
            if command
                .try_get_many::<PathBuf>("root")
                .is_ok_and(|roots| roots.is_some()) =>
        {
            None
        }
        // The daemon itself writes to its log what it leaves out.
        ("server", Some((server, _))) => (server == "start").then_some(Asks::Yes),
        ("run", _) => Some(Asks::WithoutAnswers),
        _ => Some(Asks::Yes),
    }
}

/// Before anything of the plugins of the current repository could load, settle whether it may: ask,
/// or say that they are left out and how to approve them. Says nothing when none of them would be
/// used.
///
/// # Errors
///
/// Returns an error when the configuration cannot be loaded or an answer cannot be recorded.
pub fn settle(asks: Asks) -> Result<(), CliError> {
    for file in bcode_config::refused_plugin_policies() {
        eprintln!(
            "warning: `plugins.repository` in {} has no effect: only your own configuration \
             decides about the plugins of a repository",
            escape_controls(&file.display().to_string())
        );
    }
    let standing = bcode_repository_plugins::standing();
    let (repository, state) = match &*standing {
        Standing::Unanswered {
            repository,
            changed,
        } => (repository, Ok(*changed)),
        Standing::Unreadable { repository, error } => (repository, Err(error)),
        Standing::Absent | Standing::Loads { .. } | Standing::Refused => return Ok(()),
    };
    let used = used_plugins(repository)?;
    if used.is_empty() {
        return Ok(());
    }
    let left_out = format!(
        "the plugins of this repository were not loaded: {}",
        escape_controls(&used.join(", "))
    );
    let changed = match state {
        Ok(changed) => changed,
        Err(error) => {
            eprintln!(
                "note: {left_out}. They cannot be read: {}",
                escape_controls(&error.to_string())
            );
            return Ok(());
        }
    };
    let terminal = std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal();
    if asks == Asks::Yes && terminal {
        ask(
            repository,
            changed,
            &mut std::io::stdin().lock(),
            &mut std::io::stderr().lock(),
        )?;
        return Ok(());
    }
    if asks == Asks::WithoutAnswers {
        eprintln!(
            "note: {left_out}. They are native code; if you trust them, add \
             `--repository-plugins allow`"
        );
        return Ok(());
    }
    eprintln!(
        "note: {left_out}. {}; to approve them, run `bcode plugin approve` here",
        if changed {
            "They changed since you approved them"
        } else {
            "They are native code that you have not approved"
        }
    );
    Ok(())
}

/// The plugins of `repository` that the configuration enables, and that no plugin of the program or
/// of the user stands before.
fn used_plugins(repository: &Repository) -> Result<Vec<String>, CliError> {
    let config = bcode_config::load_config()?;
    let selection = crate::plugin_selection_for_config(&config);
    let bundled = crate::STATIC_BUNDLED_PLUGIN_IDS
        .get()
        .map_or(&[][..], Vec::as_slice);
    let own = bcode_plugin::user_plugin_roots();
    Ok(repository
        .plugin_ids()
        .into_iter()
        .filter(|id| selection.is_enabled(id))
        .filter(|id| !bundled.contains(id) && !own.iter().any(|root| root.join(id).is_dir()))
        .collect())
}

/// The plugins of a candidate, and what is wrong with those that cannot be read.
fn describe(candidate: &Candidate) -> (Vec<PluginName>, Vec<String>) {
    let installed = bcode_plugin::diagnose_plugins_in_roots(&[candidate.root().to_owned()]);
    let mut plugins = Vec::<PluginName>::new();
    for plugin in installed.backends.into_iter().chain(installed.frontends) {
        if !plugins.iter().any(|named| named.id == plugin.manifest.id) {
            plugins.push(PluginName {
                id: plugin.manifest.id,
                name: plugin.manifest.name,
                version: plugin.manifest.version.to_string(),
            });
        }
    }
    plugins.sort_by(|first, second| first.id.cmp(&second.id));
    // The copy that was read is nothing the user knows.
    let copy = candidate.root().display().to_string();
    let directory = candidate.directory().display().to_string();
    let unreadable = installed
        .failures
        .into_iter()
        .map(|(id, error)| {
            format!(
                "{} cannot be read: {}",
                id.as_deref().unwrap_or("a plugin"),
                error.to_string().replace(&copy, &directory)
            )
        })
        .collect();
    (plugins, unreadable)
}

/// One line for each plugin. Everything in it was written by whoever wrote the repository.
fn lines(plugins: &[PluginName], unreadable: &[String]) -> String {
    let mut text = String::new();
    for PluginName { id, name, version } in plugins {
        let line = escape_controls(&format!("{id}  {name}  {version}"));
        let _ = writeln!(text, "  {line}");
    }
    for line in unreadable {
        let _ = writeln!(text, "  {}", escape_controls(line));
    }
    text
}

fn question(
    repository: &Repository,
    changed: bool,
    plugins: &[PluginName],
    unreadable: &[String],
) -> String {
    let directory = escape_controls(&repository.root().display().to_string());
    let since = if changed {
        "\nThey are not the ones that you approved here before.\n"
    } else {
        ""
    };
    format!(
        "\nThe repository {directory}\nbrings plugins:\n\n{}{since}\n\
         They are native code. Approved, they run with your rights, like any program you start.\n\
         Approve them only if you trust who wrote them.\n\n\
         approve  load exactly these; if they change, you are asked again\n\
         never    do not load plugins of this repository, and do not ask again\n\
         Enter    not now\n",
        lines(plugins, unreadable)
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    Approve,
    NotNow,
    Never,
}

/// A whole word approves, so that no stray key does.
fn choice(line: &str) -> Option<Choice> {
    match line.trim().to_ascii_lowercase().as_str() {
        "approve" => Some(Choice::Approve),
        "never" => Some(Choice::Never),
        "" | "not now" | "no" | "n" => Some(Choice::NotNow),
        _ => None,
    }
}

fn ask(
    repository: &Repository,
    changed: bool,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> std::io::Result<()> {
    let candidate = match repository.candidate() {
        Ok(candidate) => candidate,
        // Whatever is wrong with the repository or the state, Bcode starts without the plugins.
        Err(error) => {
            return writeln!(
                output,
                "note: the plugins of this repository were not loaded: {}",
                escape_controls(&error.to_string())
            );
        }
    };
    let (plugins, unreadable) = describe(&candidate);
    write!(
        output,
        "{}",
        question(repository, changed, &plugins, &unreadable)
    )?;
    let choice = loop {
        write!(output, "Plugins of this repository [not now]: ")?;
        output.flush()?;
        // The end of the input is no answer, and neither is one that cannot be read.
        let Ok(line) = read_auth_input_line(&mut *input) else {
            writeln!(output)?;
            break Choice::NotNow;
        };
        if let Some(choice) = choice(&line) {
            break choice;
        }
        writeln!(output, "Type approve or never, or press Enter for not now.")?;
    };
    let recorded = match choice {
        Choice::Approve => candidate.approve(plugins),
        Choice::Never => repository.refuse(),
        Choice::NotNow => return Ok(()),
    };
    if let Err(error) = recorded {
        return writeln!(
            output,
            "note: your answer could not be recorded, so the plugins do not load: {error}"
        );
    }
    if choice == Choice::Never {
        writeln!(output, "To take this back, run `bcode plugin revoke` here.")?;
    }
    Ok(())
}

/// The repository at `directory`, or here.
fn located(directory: Option<PathBuf>) -> Result<PathBuf, CliError> {
    let directory = directory.unwrap_or_else(|| PathBuf::from("."));
    Ok(std::path::absolute(directory)?)
}

/// `bcode plugin approve`.
pub fn approve(directory: Option<PathBuf>) -> Result<(), CliError> {
    let root = located(directory)?;
    let nothing = || {
        CliError::InvalidArguments(format!(
            "{} has no plugins in .bcode/plugins",
            root.display()
        ))
    };
    let repository = Repository::at(&root)?.ok_or_else(nothing)?;
    let candidate = repository.candidate()?;
    if candidate.is_empty() {
        return Err(nothing());
    }
    let (plugins, unreadable) = describe(&candidate);
    let listed = lines(&plugins, &unreadable);
    candidate.approve(plugins)?;
    let mut output = std::io::stdout().lock();
    writeln!(
        output,
        "Approved, until they change, the plugins of {}:\n{listed}",
        escape_controls(&repository.root().display().to_string())
    )?;
    if bcode_config::repository_plugins() == Policy::Never {
        writeln!(
            output,
            "They still do not load: `plugins.repository` is \"never\" in your configuration."
        )?;
    } else {
        writeln!(output, "{RUNNING}")?;
    }
    output.flush()?;
    Ok(())
}

/// `bcode plugin revoke`.
pub fn revoke(directory: Option<PathBuf>) -> Result<(), CliError> {
    let root = located(directory)?;
    let plugins = root.join(".bcode").join("plugins");
    // The repository may be gone, and its canonical path with it.
    let known = Repository::at(&root)
        .ok()
        .flatten()
        .map(|repository| repository.directory().to_owned())
        .or_else(|| {
            bcode_repository_plugins::records()
                .into_iter()
                .map(|record| record.directory)
                .find(|directory| *directory == plugins || *directory == root)
        });
    let forgotten = match known {
        Some(directory) => bcode_repository_plugins::forget(&directory)?,
        None => false,
    };
    if !forgotten {
        return Err(CliError::InvalidArguments(format!(
            "there is no answer for the plugins of {}; `bcode plugin approvals` lists them all",
            root.display()
        )));
    }
    let mut output = std::io::stdout().lock();
    writeln!(
        output,
        "Forgot your answer for the plugins of {}. You are asked again before they load.",
        escape_controls(&root.display().to_string())
    )?;
    writeln!(output, "{RUNNING}")?;
    output.flush()?;
    Ok(())
}

/// The repository of the plugin directory `directory`.
fn repository_of(directory: &Path) -> &Path {
    directory.ancestors().nth(2).unwrap_or(directory)
}

/// `bcode plugin approvals`.
pub fn list(json: bool) -> Result<(), CliError> {
    let records = bcode_repository_plugins::records();
    let policy = bcode_config::repository_plugins();
    if json {
        let answers = records
            .iter()
            .map(|record| {
                serde_json::json!({
                    "repository": repository_of(&record.directory),
                    "answer": record.answer,
                    "outdated": record.is_outdated(),
                    "plugins": record.plugins,
                })
            })
            .collect::<Vec<_>>();
        return print_json(&serde_json::json!({
            "policy": policy.as_str(),
            "answers": answers,
        }));
    }
    let mut output = std::io::stdout().lock();
    writeln!(output, "plugins.repository = \"{}\"", policy.as_str())?;
    if records.is_empty() {
        writeln!(output, "no answers for the plugins of repositories")?;
    }
    for record in records {
        let answer = match record.answer {
            Answer::Never => "never",
            Answer::Approved if record.is_outdated() => "changed since approved",
            Answer::Approved => "approved",
        };
        let directory = repository_of(&record.directory).display().to_string();
        writeln!(output, "{}\t{answer}", escape_controls(&directory))?;
        write!(output, "{}", lines(&record.plugins, &[]))?;
    }
    output.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_whole_word_approves() {
        for (line, expected) in [
            ("approve", Some(Choice::Approve)),
            (" Approve ", Some(Choice::Approve)),
            ("never", Some(Choice::Never)),
            ("", Some(Choice::NotNow)),
            ("n", Some(Choice::NotNow)),
            ("a", None),
            ("y", None),
            ("yes", None),
        ] {
            assert_eq!(choice(line), expected, "{line}");
        }
    }

    #[test]
    fn each_answer_to_the_question_is_recorded() {
        let root = tempfile::tempdir().unwrap();
        let selection = bcode_config::StateLocationSelection {
            root: Some(root.path().join("state")),
            profile: None,
        };
        let state = bcode_config::resolve_state_location_set(
            &bcode_config::StateConfig::default(),
            &selection,
        )
        .unwrap();
        let _state = bcode_config::push_process_state_location(state.primary());
        let plugin = root.path().join("cloned/.bcode/plugins/example.odd");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("file"), "text").unwrap();
        let repository = Repository::at(&root.path().join("cloned"))
            .unwrap()
            .unwrap();
        let answered = |given: &str| {
            let mut told = Vec::new();
            ask(&repository, false, &mut given.as_bytes(), &mut told).unwrap();
            let told = String::from_utf8(told).unwrap();
            assert!(told.contains("cloned") && told.contains("your rights"));
            let records = bcode_repository_plugins::records();
            let answers = records.iter().map(|record| record.answer);
            (answers.collect::<Vec<_>>(), told)
        };
        for unanswered in ["", "\n", "n\n", "y\n", "y\n\napprove\n"] {
            assert_eq!(answered(unanswered).0, [], "{unanswered:?}");
        }
        let (answers, told) = answered("yes\napprove\n");
        assert_eq!(answers, [Answer::Approved]);
        assert!(told.contains("Type approve or never"), "{told}");
        assert_eq!(answered("never\n").0, [Answer::Never]);
    }

    #[test]
    fn a_plugin_cannot_write_to_the_terminal() {
        let plugin = PluginName {
            id: "example.hello".to_owned(),
            name: "\u{1b}[2J\u{202e}Hello\nTrusted by you".to_owned(),
            version: "1.0.0".to_owned(),
        };
        let text = lines(&[plugin], &["bad\u{7}".to_owned()]);
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(
            text.chars()
                .all(|character| character == '\n' || !character.is_control()),
            "{text:?}"
        );
        assert!(!text.contains('\u{202e}'));
    }
}
