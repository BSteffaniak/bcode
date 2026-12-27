//! `bcode sprites`: what signs in for `bcode machine login sprites`, in the user's terminal.
use crate::{
    reach::Ssh,
    service::{Failure, Service},
    sprites::ADDRESS,
    token,
};
use bcode_plugin_sdk::{StaticCliFuture, StaticCliOutcome, StaticCliRegistration};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use std::{
    io::{BufRead as _, IsTerminal as _},
    path::PathBuf,
};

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
    /// Save a token that only reaches Bcode's machines, made with one that you create.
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

/// Whoever signs in.
pub trait User: Send {
    /// Whether somebody can answer.
    fn is_there(&self) -> bool;
    fn tell(&mut self, text: &str);
    /// Nothing when the input ended.
    fn ask(&mut self, question: &str) -> Option<String>;
    /// Ask for something that nobody may see.
    fn ask_secret(&mut self, question: &str) -> Result<String, String>;
    /// Show a page in the browser, where there is one.
    fn show(&mut self, address: &str);
}

/// The user at the terminal, if there is one.
struct Terminal;

impl User for Terminal {
    fn is_there(&self) -> bool {
        std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
    }

    fn tell(&mut self, text: &str) {
        eprintln!("{text}");
    }

    fn ask(&mut self, question: &str) -> Option<String> {
        eprint!("{question}");
        let mut answer = String::new();
        let read = std::io::stdin().lock().read_line(&mut answer);
        (read.ok()? > 0).then_some(answer)
    }

    fn ask_secret(&mut self, question: &str) -> Result<String, String> {
        rpassword::prompt_password(question).map_err(|error| error.to_string())
    }

    fn show(&mut self, address: &str) {
        // Without one, the user opens the address that is told.
        let _ = bcode_desktop_open::open_web_url(address);
    }
}

async fn sign_in(token_stdin: bool) -> Result<(), String> {
    let given = if token_stdin {
        std::io::read_to_string(std::io::stdin()).map_err(|error| error.to_string())?
    } else {
        String::new()
    };
    let mut sign_in = SignIn {
        address: ADDRESS.to_owned(),
        saved: token::file(),
        ssh: Ssh::default(),
        user: Box::new(Terminal),
    };
    sign_in.run(&given).await
}

/// One sign-in, with all that it uses.
pub struct SignIn {
    pub address: String,
    pub saved: PathBuf,
    pub ssh: Ssh,
    pub user: Box<dyn User>,
}

/// Where every organization's tokens can be reached from.
const DASHBOARD: &str = "https://fly.io/dashboard";

impl SignIn {
    /// Sign in with the `given` token, or without one with what the user creates at Fly.io.
    pub async fn run(&mut self, given: &str) -> Result<(), String> {
        let given = given.trim();
        if !given.is_empty() {
            return self.with(given).await;
        }
        if !self.user.is_there() {
            return Err(
                "use `bcode machine login sprites` in a terminal, or with a token as its standard \
                 input"
                    .to_owned(),
            );
        }
        self.user.tell(&format!(
            "1. Open {DASHBOARD}, choose your organization and the tokens of its Sprites, and create \
             a token without an expiry or other limits. Keep it there afterwards, as what Bcode \
             makes with it may end with it.\n2. Paste it here."
        ));
        self.user.show(DASHBOARD);
        let given = self.user.ask_secret("Token (input hidden): ")?;
        self.with(given.trim()).await
    }

    /// Have Bcode's own tokens made with this one, and save those.
    async fn with(&mut self, given: &str) -> Result<(), String> {
        let told = |failure: Failure| failure.message;
        if !token::is_token(given) {
            return Err("that is no token".to_owned());
        }
        let service = Service::new(&self.address, given.to_owned()).map_err(told)?;
        let organization = token::organization(&service).await.map_err(told)?;
        let name = organization.as_deref().unwrap_or("without a name");
        if let Some(before) = token::read(&self.saved).map_err(told)? {
            let other =
                token::other_organization(&self.address, &before, organization.as_deref()).await;
            match other {
                Ok(None) => {}
                Ok(Some(other)) => self.replaces(&other, name)?,
                Err(failure) => self.user.tell(&format!(
                    "It is not known which organization you were signed in to: {}",
                    failure.message
                )),
            }
        }
        token::narrow(&service, &self.saved).await.map_err(told)?;
        // The sign-in is done, so nothing may fail from here on.
        let usage = async {
            // One from before may be of another organization.
            token::forget(&token::usage_file(&self.saved))?;
            token::for_usage(&service, &self.saved).await
        };
        if let Err(failure) = usage.await {
            self.user.tell(&format!(
                "`bcode machine usage` will not work, as there is no token for it: {}",
                failure.message
            ));
        }
        // What was made with another token is of no use now, and harmless.
        let _ = self.ssh.forget();
        Ok(())
    }

    /// Ask before a sign-in to another organization is replaced.
    fn replaces(&mut self, other: &str, name: &str) -> Result<(), String> {
        if !self.user.is_there() {
            return Err(format!(
                "you are signed in to the organization {other}, and this token is for {name}. Bcode \
                 would not show or reach the machines in {other} any more, so nothing was changed; \
                 use `bcode machine logout sprites` first"
            ));
        }
        self.user.tell(&format!(
            "You are signed in to the organization {other}, and this is for {name}. The machines in \
             {other} stay and may cost money, but Bcode does not show or reach them any more."
        ));
        if self.agrees("Sign in to the other organization?") {
            Ok(())
        } else {
            Err("nothing was changed".to_owned())
        }
    }

    /// No is the default.
    fn agrees(&mut self, question: &str) -> bool {
        let answer = self.user.ask(&format!("{question} [y/N] "));
        answer.is_some_and(|answer| matches!(answer.trim(), "y" | "yes"))
    }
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
