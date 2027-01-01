//! Getting a repository ready: its workflows, and what their agents sign in with.
use crate::{
    git::{output, run},
    job::{self, Job},
    reply::{github::Gh, mention::is_taken},
};
use clap::ValueEnum;
use serde::Deserialize;
use std::{io::Write as _, path::Path};

const WORKFLOW: &str = include_str!("workflow.yml");

/// The workflows of the jobs that start by themselves, and what they do.
const REPLIES: [(&str, &str, &str); 2] = [
    (
        "review",
        include_str!("reply/review.yml"),
        "review each pull request of people with write access, and others when asked",
    ),
    (
        "mention",
        include_str!("reply/mention.yml"),
        "answer people with write access, and open or update a pull request for them",
    ),
];

/// What agents in workflows can sign in with. Without an explicit `agent`, the first one that a
/// repository has is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SignIn {
    /// An Anthropic API key (Claude Code).
    AnthropicKey,
    /// A Claude subscription (Claude Code).
    ClaudeSubscription,
    /// An `OpenAI` API key (Bcode's agent).
    OpenaiKey,
    /// An `OpenRouter` API key (Bcode's agent).
    OpenrouterKey,
    /// An xAI API key (Bcode's agent).
    XaiKey,
    /// An `OpenCode` Go API key (Bcode's agent).
    OpencodeGoKey,
}

impl SignIn {
    const fn title(self) -> &'static str {
        match self {
            Self::AnthropicKey => "Anthropic API key, billed by use",
            Self::ClaudeSubscription => "Claude subscription",
            Self::OpenaiKey => "OpenAI API key, billed by use",
            Self::OpenrouterKey => "OpenRouter API key, billed by use",
            Self::XaiKey => "xAI API key, billed by use",
            Self::OpencodeGoKey => "OpenCode Go API key, billed by use",
        }
    }

    /// The repository's secret that holds it.
    const fn secret(self) -> &'static str {
        match self {
            Self::AnthropicKey => "ANTHROPIC_API_KEY",
            Self::ClaudeSubscription => "CLAUDE_CODE_OAUTH_TOKEN",
            Self::OpenaiKey => "OPENAI_API_KEY",
            Self::OpenrouterKey => "OPENROUTER_API_KEY",
            Self::XaiKey => "XAI_API_KEY",
            Self::OpencodeGoKey => "OPENCODE_GO_API_KEY",
        }
    }

    /// Gets it from the user.
    fn obtain(self) -> Result<String, String> {
        match self {
            Self::AnthropicKey
            | Self::OpenaiKey
            | Self::OpenrouterKey
            | Self::XaiKey
            | Self::OpencodeGoKey => hidden("Paste the API key (input hidden): "),
            Self::ClaudeSubscription => {
                println!(
                    "Your browser opens. Check there which Claude account it is signed in with."
                );
                let status = std::process::Command::new("claude")
                    .arg("setup-token")
                    .status()
                    .map_err(|error| format!("could not run claude: {error}"))?;
                if !status.success() {
                    return Err("claude setup-token did not finish".to_owned());
                }
                let token = hidden("Paste the token (input hidden): ")?;
                bcode_claude_code::parse_setup_token(&token)
            }
        }
    }
}

/// A secret of the repository. Nobody can read its value.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Secret {
    name: String,
    updated_at: String,
}

/// What to change without asking.
#[derive(Debug, Default)]
pub struct Changes {
    /// Sign in with these, each replacing only its own secret.
    pub sign_in: Vec<SignIn>,
    /// Sign out of these.
    pub sign_out: Vec<SignIn>,
}

/// Adds the workflows that the repository lacks, changes its sign-ins and, if the user agrees, lets
/// workflows open pull requests. What is right already stays as it is, so this can run again at any
/// time.
pub fn init(
    root: &Path,
    mut repositories: Vec<String>,
    jobs: &[String],
    name: &str,
    changes: &Changes,
) -> Result<(), String> {
    if repositories.is_empty() {
        let own = output(
            root,
            "gh",
            &[
                "repo",
                "view",
                "--json",
                "nameWithOwner",
                "--jq",
                ".nameWithOwner",
            ],
        )?;
        repositories.push(own.trim().to_owned());
    }
    check_name(root, name)?;
    for repository in &repositories {
        if jobs.is_empty() {
            for job in job::bundled_names() {
                add_workflow(root, repository, job, name)?;
            }
            for (job, _, does) in REPLIES {
                offer(root, repository, job, name, does)?;
            }
        }
        for job in jobs {
            add_workflow(root, repository, job, name)?;
        }
    }
    if changes.sign_in.is_empty() && changes.sign_out.is_empty() {
        choose(root, &repositories)?;
    } else {
        for sign_in in &changes.sign_out {
            leave(root, &repositories, *sign_in)?;
        }
        for sign_in in &changes.sign_in {
            enter(root, &repositories, *sign_in)?;
        }
    }
    for repository in &repositories {
        allow_pull_requests(root, repository)?;
    }
    Ok(())
}

/// Shows the sign-ins and changes them, in all of the repositories alike, until the user is done.
fn choose(root: &Path, repositories: &[String]) -> Result<(), String> {
    let question = if repositories.len() > 1 {
        "Number to change in all of them, or Enter when done: "
    } else {
        "Number to change, or Enter when done: "
    };
    loop {
        let mut there = Vec::new();
        for repository in repositories {
            let secrets = secrets(root, repository)?;
            println!(
                "\n{repository}: what its agents sign in with\n{}",
                table(&secrets)
            );
            there.extend(secrets);
        }
        let answer = ask(question)?;
        if answer.is_empty() {
            return Ok(());
        }
        let chosen = answer
            .parse::<usize>()
            .ok()
            .and_then(|number| SignIn::value_variants().get(number.checked_sub(1)?));
        let Some(chosen) = chosen.copied() else {
            println!("There is no {answer}.");
            continue;
        };
        let there = there.iter().any(|secret| secret.name == chosen.secret());
        let result = if there {
            match ask("r to replace it, d to sign out, or Enter to keep it: ")?.as_str() {
                "r" => enter(root, repositories, chosen),
                "d" => leave(root, repositories, chosen),
                _ => Ok(()),
            }
        } else {
            enter(root, repositories, chosen)
        };
        // One that did not work is no reason to end; the user sees what is there now.
        if let Err(error) = result {
            println!("{error}");
        }
    }
}

fn table(secrets: &[Secret]) -> String {
    let mut used = false;
    let mut lines = Vec::new();
    for (index, sign_in) in SignIn::value_variants().iter().enumerate() {
        let state = secrets
            .iter()
            .find(|secret| secret.name == sign_in.secret())
            .map_or_else(
                || "not signed in".to_owned(),
                |secret| {
                    let day = secret.updated_at.split('T').next().unwrap_or_default();
                    let note = if used {
                        ", not used by default while there is one above"
                    } else {
                        ""
                    };
                    used = true;
                    format!("signed in {day}{note}")
                },
            );
        lines.push(format!("  {}. {:<36}{state}\n", index + 1, sign_in.title()));
    }
    lines.concat()
}

fn secrets(root: &Path, repository: &str) -> Result<Vec<Secret>, String> {
    let text = output(
        root,
        "gh",
        &[
            "secret",
            "list",
            "--repo",
            repository,
            "--json",
            "name,updatedAt",
        ],
    )?;
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&text).map_err(|error| format!("gh: {error}"))
}

fn enter(root: &Path, repositories: &[String], sign_in: SignIn) -> Result<(), String> {
    let value = sign_in.obtain()?;
    if value.is_empty() {
        return Err("Nothing was given, so nothing changed.".to_owned());
    }
    for repository in repositories {
        run(
            root,
            "gh",
            &["secret", "set", sign_in.secret(), "--repo", repository],
            Some(&value),
        )?;
        println!("{repository} has the secret {}.", sign_in.secret());
    }
    Ok(())
}

fn leave(root: &Path, repositories: &[String], sign_in: SignIn) -> Result<(), String> {
    for repository in repositories {
        if secrets(root, repository)?
            .iter()
            .any(|secret| secret.name == sign_in.secret())
        {
            output(
                root,
                "gh",
                &["secret", "delete", sign_in.secret(), "--repo", repository],
            )?;
        }
        println!("{repository} has no secret {}.", sign_in.secret());
    }
    println!("What it held stays valid until you revoke it where you made it.");
    Ok(())
}

/// Refuses a name that would notify somebody each time, or that is none.
fn check_name(root: &Path, name: &str) -> Result<(), String> {
    let sign = name.chars().next().unwrap_or(' ');
    let is_word = name.len() > 1
        && "/@!".contains(sign)
        && name[1..]
            .chars()
            .all(|letter| letter.is_ascii_alphanumeric() || "-_".contains(letter));
    if !is_word {
        return Err(format!(
            "`{name}` cannot be the bot's name: it takes `/`, `@` or `!` and then letters, digits or \
             hyphens, such as `/bcode`"
        ));
    }
    if name.starts_with('@') {
        let token = output(root, "gh", &["auth", "token"])?.trim().to_owned();
        if is_taken(&Gh { token }, name, "")? {
            return Err(format!(
                "`{name}` is the login of somebody on GitHub, who would be notified each time. Take \
                 another name, such as `/bcode`."
            ));
        }
    }
    Ok(())
}

fn workflow_path(repository: &str, job: &str) -> String {
    format!("repos/{repository}/contents/.github/workflows/agents-{job}.yml")
}

fn has_workflow(root: &Path, repository: &str, job: &str) -> Result<bool, String> {
    match output(
        root,
        "gh",
        &["api", &workflow_path(repository, job), "--silent"],
    ) {
        Ok(_) => Ok(true),
        Err(error) if error.contains("404") => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether the workflow is there already. It stays as it is then, which the user is told.
fn is_kept(root: &Path, repository: &str, job: &str) -> Result<bool, String> {
    let is_there = has_workflow(root, repository, job)?;
    if is_there {
        println!("Kept .github/workflows/agents-{job}.yml in {repository} as it is.");
    }
    Ok(is_there)
}

/// Adds a job that starts by itself, if the user wants it.
fn offer(root: &Path, repository: &str, job: &str, name: &str, does: &str) -> Result<(), String> {
    if is_kept(root, repository, job)? {
        return Ok(());
    }
    let answer = ask(&format!(
        "Shall agents in {repository} {does}? They start by themselves and use its sign-in, up to 20 \
         times a day. [y/N] "
    ))?;
    if matches!(answer.to_lowercase().as_str(), "y" | "yes") {
        add_workflow(root, repository, job, name)?;
    }
    Ok(())
}

/// The workflow of a job, whose bot has this name.
fn workflow(root: &Path, job: &str, name: &str) -> Result<String, String> {
    if let Some((_, workflow, _)) = REPLIES.iter().find(|(reply, _, _)| *reply == job) {
        return Ok(workflow.replace("NAME", name));
    }
    let title = Job::load(root, job)?.title;
    let title = serde_json::to_string(&title).map_err(|error| error.to_string())?;
    Ok(WORKFLOW.replace("TITLE", &title).replace("JOB", job))
}

fn add_workflow(root: &Path, repository: &str, job: &str, name: &str) -> Result<(), String> {
    if is_kept(root, repository, job)? {
        return Ok(());
    }
    let path = workflow_path(repository, job);
    let workflow = workflow(root, job, name)?;
    let encoded = run(root, "base64", &[], Some(&workflow))?.replace('\n', "");
    output(
        root,
        "gh",
        &[
            "api",
            &path,
            "--silent",
            "--method",
            "PUT",
            "--field",
            // It changes nothing that is worth testing.
            &format!("message=Add the workflow agents-{job} [skip ci]"),
            "--field",
            &format!("content={encoded}"),
        ],
    )?;
    println!("Added .github/workflows/agents-{job}.yml to {repository}.");
    Ok(())
}

fn allow_pull_requests(root: &Path, repository: &str) -> Result<(), String> {
    let path = format!("repos/{repository}/actions/permissions/workflow");
    let allowed = output(
        root,
        "gh",
        &["api", &path, "--jq", ".can_approve_pull_request_reviews"],
    )?;
    if allowed.trim() == "true" {
        return Ok(());
    }
    let answer = ask(&format!(
        "GitHub does not let workflows open pull requests in {repository} yet. Allow it, so that \
         the agents can? The same setting lets workflows approve pull requests. [Y/n] "
    ))?;
    if !matches!(answer.to_lowercase().as_str(), "" | "y" | "yes") {
        println!("Runs push a branch then, and link to it.");
        return Ok(());
    }
    output(
        root,
        "gh",
        &[
            "api",
            &path,
            "--method",
            "PUT",
            "--field",
            "can_approve_pull_request_reviews=true",
        ],
    )?;
    println!("Workflows may now open pull requests in {repository}.");
    Ok(())
}

fn hidden(prompt: &str) -> Result<String, String> {
    rpassword::prompt_password(prompt)
        .map(|text| text.trim().to_owned())
        .map_err(|error| error.to_string())
}

fn ask(prompt: &str) -> Result<String, String> {
    print!("{prompt}");
    std::io::stdout()
        .flush()
        .map_err(|error| error.to_string())?;
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|error| error.to_string())?;
    Ok(answer.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_says_which_sign_in_is_used() {
        let secret = |sign_in: SignIn| Secret {
            name: sign_in.secret().to_owned(),
            updated_at: "2026-12-25T10:00:00Z".to_owned(),
        };
        let none = table(&[]);
        assert_eq!(
            none.matches("not signed in").count(),
            SignIn::value_variants().len(),
            "{none}"
        );
        let one = table(&[secret(SignIn::OpenaiKey)]);
        assert!(one.contains("signed in 2026-12-25\n"), "{one}");
        let both = table(&[
            secret(SignIn::ClaudeSubscription),
            secret(SignIn::AnthropicKey),
            secret(SignIn::OpenaiKey),
        ]);
        let second = both.lines().nth(1).expect("line");
        assert!(
            second.ends_with("not used by default while there is one above"),
            "{both}"
        );
        let third = both.lines().nth(2).expect("line");
        assert!(
            third.ends_with("not used by default while there is one above"),
            "{both}"
        );
    }

    #[test]
    fn the_workflow_is_complete() {
        let root = tempfile::tempdir().expect("root");
        let text = workflow(root.path(), "readme", "/bcode").expect("workflow");
        assert!(text.starts_with("name: \"README accuracy\"\n"), "{text}");
        assert!(text.contains("      job: readme\n"));
        for job in ["review", "mention"] {
            let text = workflow(root.path(), job, "/helper").expect("workflow");
            assert!(text.contains("      name: \"/helper\"\n"), "{text}");
            assert!(!text.contains("NAME"), "{text}");
        }
    }

    #[test]
    fn a_name_is_one_word_with_a_sign() {
        for name in ["", "/", "bcode", "/a b", "/a\"b", "@a/b"] {
            assert!(check_name(Path::new("."), name).is_err(), "{name:?}");
        }
        assert!(check_name(Path::new("."), "/bcode").is_ok());
    }
}
