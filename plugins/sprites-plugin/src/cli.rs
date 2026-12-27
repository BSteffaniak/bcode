//! `bcode sprites`: what signs in for `bcode machine login sprites`, in the user's terminal.
use crate::{
    reach::Ssh,
    service::{Failure, Service},
    sprites::ADDRESS,
    token::{self, CALLED},
};
use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use std::io::BufRead as _;

#[derive(Debug, Parser)]
#[command(
    name = "sprites",
    about = "Sign in to Fly.io Sprites for `bcode machine`"
)]
struct Cli {
    #[command(subcommand)]
    command: Operation,
}

#[derive(Debug, Subcommand)]
enum Operation {
    /// Save a token that only reaches Bcode's machines, made with one that you create at Fly.io.
    Login {
        /// Read your token from standard input.
        #[arg(long)]
        token_stdin: bool,
    },
}

/// The arguments that sign in.
pub fn login(token_stdin: bool) -> Vec<String> {
    let mut words = vec!["sprites".to_owned(), "login".to_owned()];
    if token_stdin {
        words.push("--token-stdin".to_owned());
    }
    words
}

/// The command contribution for statically linked hosts.
#[must_use]
pub fn registration() -> StaticCliRegistration {
    StaticCliRegistration {
        requires_daemon: |_| false,
        command: Cli::command,
        invoke,
        invoke_with_execution: None,
    }
}

fn invoke(matches: clap::ArgMatches) -> StaticCliFuture {
    Box::pin(async move {
        let cli = Cli::from_arg_matches(&matches).map_err(|error| error.to_string())?;
        let Operation::Login { token_stdin } = cli.command;
        sign_in(token_stdin).await?;
        Ok(StaticCliOutcome::default())
    })
}

async fn sign_in(token_stdin: bool) -> Result<(), String> {
    let given = if token_stdin {
        std::io::read_to_string(std::io::stdin())
    } else {
        eprintln!(
            "Create a token without an end at https://fly.io/dashboard/ORGANIZATION/sprites/tokens."
        );
        rpassword::prompt_password("Paste it (input hidden): ")
    };
    let given = given.map_err(|error| error.to_string())?.trim().to_owned();
    if given.is_empty() || given.contains(|letter: char| !letter.is_ascii_graphic()) {
        return Err("that is no token".to_owned());
    }
    let told = |failure: Failure| failure.message;
    let service = Service::new(ADDRESS, given).map_err(told)?;
    let organization = token::organization(&service).await.map_err(told)?;
    let name = organization.as_deref().unwrap_or("without a name");
    let before = token::read(&token::file()).map_err(told)?;
    if let Some(before) = &before {
        match token::other_organization(ADDRESS, before, organization.as_deref()).await {
            Ok(None) => {}
            Ok(Some(other)) if token_stdin => return Err(other_first(&other, name)),
            Ok(Some(other)) => {
                eprintln!(
                    "You are signed in to the organization {other}, and this token is for {name}. \
                     The machines in {other} stay and may cost money, but Bcode does not show or \
                     reach them any more."
                );
                if !agreed("Sign in to the other organization?") {
                    return Err("nothing was changed".to_owned());
                }
            }
            Err(failure) => eprintln!(
                "It is not known which organization you were signed in to: {}",
                failure.message
            ),
        }
    }
    let id = token::narrow(&service, &token::file())
        .await
        .map_err(told)?;
    // What was made with another token is of no use now, and harmless.
    let _ = Ssh::default().forget();
    eprintln!(
        "Signed in to the organization {name}. Saved a token of its own, “{CALLED}”, that only \
         reaches sprites of Bcode. Yours was not saved, and Bcode does not need it any more."
    );
    if before.is_some() {
        eprintln!("The “{CALLED}” that was saved before is valid until you revoke it at Fly.io.");
    }
    if !token_stdin {
        let agreed = agreed("Revoke yours, with every token that was made from it?");
        if agreed && let Err(failure) = token::revoke(&service, &id).await {
            // The sign-in is done.
            eprintln!("It was not revoked: {}", failure.message);
        }
    }
    Ok(())
}

/// Why a sign-in without a question does not replace one to another organization.
fn other_first(other: &str, name: &str) -> String {
    format!(
        "you are signed in to the organization {other}, and this token is for {name}. Bcode would \
         not show or reach the machines in {other} any more, so nothing was changed; use `bcode \
         machine logout sprites` first"
    )
}

/// Ask in the terminal. No is the default.
fn agreed(question: &str) -> bool {
    eprint!("{question} [y/N] ");
    let mut answer = String::new();
    let read = std::io::stdin().lock().read_line(&mut answer);
    read.is_ok() && matches!(answer.trim(), "y" | "yes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_program_that_signs_in_understands_its_arguments() {
        for stdin in [false, true] {
            let cli = Cli::try_parse_from(login(stdin)).expect("arguments");
            let Operation::Login { token_stdin } = cli.command;
            assert_eq!(token_stdin, stdin);
        }
    }
}
