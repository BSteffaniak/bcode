//! `bcode sprites`: what signs in for `bcode machine login sprites`, in the user's terminal.
use crate::{
    flyctl::{self, Flyctl, Instead},
    reach::Ssh,
    service::{Failure, Service},
    sprites::ADDRESS,
    token::{self, Given},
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
    /// Save a token that only reaches Bcode's machines, made with `flyctl` or with one that you create.
    Login {
        /// Read your token from standard input. Without one there, `flyctl` makes it.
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
        flyctl: Flyctl::default(),
        user: Box::new(Terminal),
    };
    sign_in.run(&given).await
}

/// One sign-in, with all that it uses.
pub struct SignIn {
    pub address: String,
    pub saved: PathBuf,
    pub ssh: Ssh,
    pub flyctl: Flyctl,
    pub user: Box<dyn User>,
}

/// Where every organization's page can be reached from.
const DASHBOARD: &str = "https://fly.io/dashboard";

/// The page for the tokens of an organization, or where to find it. `flyctl` calls the user's own
/// organization `personal`, which is not known to be its name there.
fn page(organization: Option<&str>) -> String {
    let fits = |name: &&str| {
        *name != "personal" && (name.bytes()).all(|it| it.is_ascii_alphanumeric() || it == b'-')
    };
    organization.filter(fits).map_or_else(
        || DASHBOARD.to_owned(),
        |name| format!("{DASHBOARD}/{name}/sprites/tokens"),
    )
}

/// Why a token led to no sign-in.
enum Refused {
    /// It is of no use. Another one may be.
    Token(String),
    /// Nothing is to be changed.
    Decided(String),
}

impl From<Failure> for Refused {
    fn from(failure: Failure) -> Self {
        Self::Token(failure.message)
    }
}

impl From<Refused> for String {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::Token(why) | Refused::Decided(why) => why,
        }
    }
}

impl SignIn {
    /// Sign in with the `given` token, or without one with what `flyctl` makes, or with one that the
    /// user creates.
    pub async fn run(&mut self, given: &str) -> Result<(), String> {
        let given = given.trim();
        if !given.is_empty() {
            return Ok(self.with(given).await.map(drop)?);
        }
        let instead = match self.flyctl.token(&mut *self.user)? {
            Ok((token, organization)) => {
                let done = self.with(&token).await;
                self.end(&token, done.as_ref().ok(), &organization).await;
                match done {
                    Ok(_) => return Ok(()),
                    Err(Refused::Decided(why)) => return Err(why),
                    Err(Refused::Token(why)) => Instead {
                        why: format!("The token that flyctl made is of no use: {why}"),
                        organization: Some(organization),
                    },
                }
            }
            Err(instead) => instead,
        };
        if !self.user.is_there() {
            return Err(format!(
                "{}. Or use `bcode machine login sprites` in a terminal, or with a token as its \
                 standard input",
                instead.why
            ));
        }
        self.user.tell(&format!("{}.", instead.why));
        self.pasted(instead.organization.as_deref()).await
    }

    /// End the token of `flyctl`, which nobody needs after a sign-in or without one.
    async fn end(&mut self, token: &str, used: Option<&Given>, organization: &str) {
        let ended = async {
            let service = Service::new(&self.address, token.to_owned())?;
            let id = match used {
                Some(given) if given.can_end => given.id.clone(),
                Some(_) => return Err(Failure::failed("Bcode's own would end with it")),
                None => token::id(&service).await?,
            };
            token::revoke(&service, &id).await
        };
        if let Err(failure) = ended.await {
            let advice = match used {
                Some(given) if !given.can_end => "Leave it there".to_owned(),
                _ => format!("Revoke it at {}", page(Some(organization))),
            };
            self.user.tell(&format!(
                "The token “{}” is still at Fly.io: {}. {advice}.",
                flyctl::CALLED,
                failure.message
            ));
        }
    }

    /// Sign in with a token that the user creates at Fly.io.
    async fn pasted(&mut self, organization: Option<&str>) -> Result<(), String> {
        let page = page(organization);
        let whose = if page == DASHBOARD {
            ", choose your organization and the tokens of its Sprites,"
        } else {
            ""
        };
        self.user.tell(&format!(
            "To sign in without flyctl:\n1. Open {page}{whose} and create a token without an expiry or \
             other limits.\n2. Paste it here."
        ));
        self.user.show(&page);
        let given = self.user.ask_secret("Token (input hidden): ")?;
        let given = given.trim();
        let used = self.with(given).await?;
        // It may be in use elsewhere, too.
        if used.can_end
            && self.agrees("Bcode has a token of its own now. End the one that you pasted?")
        {
            let service = Service::new(&self.address, given.to_owned());
            let ended = async { token::revoke(&service?, &used.id).await };
            if let Err(failure) = ended.await {
                // The sign-in is done.
                self.user
                    .tell(&format!("It was not ended: {}", failure.message));
            }
        }
        Ok(())
    }

    /// Have a token of Bcode's own made with this one, and save that. Returns the given one.
    async fn with(&mut self, given: &str) -> Result<Given, Refused> {
        if !flyctl::is_token(given) {
            return Err(Refused::Token("that is no token".to_owned()));
        }
        let service = Service::new(&self.address, given.to_owned())?;
        let organization = token::organization(&service).await?;
        let name = organization.as_deref().unwrap_or("without a name");
        if let Some(before) = token::read(&self.saved)? {
            let other =
                token::other_organization(&self.address, &before, organization.as_deref()).await;
            match other {
                Ok(None) => {}
                Ok(Some(other)) => self.replaces(&other, name).map_err(Refused::Decided)?,
                Err(failure) => self.user.tell(&format!(
                    "It is not known which organization you were signed in to: {}",
                    failure.message
                )),
            }
        }
        let given = token::narrow(&service, &self.saved).await?;
        // What was made with another token is of no use now, and harmless.
        let _ = self.ssh.forget();
        Ok(given)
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
