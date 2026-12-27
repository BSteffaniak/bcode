//! Fly.io's own program, `flyctl`, which can make a token when somebody is signed in to it.
use crate::cli::User;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// How it can be installed.
const INSTALL: &str = "`brew install flyctl`, or https://fly.io/docs/flyctl/install/";

/// What its token is called at Fly.io, for as long as a sign-in takes.
pub const CALLED: &str = "Bcode sign-in";

/// Why there is no token from it.
#[derive(Debug, PartialEq, Eq)]
pub struct Instead {
    /// The reason, as a sentence.
    pub why: String,
    /// The organization that the token was to be for, when that is known.
    pub organization: Option<String>,
}

/// `flyctl` on this computer, and what its environment says.
pub struct Flyctl {
    /// Where it may be, the first choice first.
    pub programs: Vec<PathBuf>,
    /// The organization of `FLY_ORG`.
    pub organization: Option<String>,
    /// The environment has a token for it, so that signing in changes nothing.
    pub has_token: bool,
}

impl Default for Flyctl {
    fn default() -> Self {
        let set = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        // The installer leaves it to the user to extend the path.
        let installed = std::env::home_dir().map(|home| home.join(".fly/bin/flyctl"));
        Self {
            programs: (["flyctl", "fly"].map(PathBuf::from).into_iter())
                .chain(installed)
                .collect(),
            organization: set("FLY_ORG"),
            has_token: ["FLY_ACCESS_TOKEN", "FLY_API_TOKEN"]
                .into_iter()
                .any(|name| set(name).is_some()),
        }
    }
}

impl Flyctl {
    /// A token called [`CALLED`], and the organization that it is for. It has no end, because one with
    /// an end or another limit cannot make Bcode's own. So the caller ends it.
    ///
    /// # Errors
    /// The user has to choose an organization first, and nobody can be asked.
    pub fn token(&self, user: &mut dyn User) -> Result<Result<(String, String), Instead>, String> {
        let without = |why: String| Instead {
            why,
            organization: None,
        };
        let Some(program) = self
            .programs
            .iter()
            .find(|it| said(it, &["version"]).is_some())
        else {
            let why = format!("With flyctl, this needs no token from you: install it ({INSTALL})");
            return Ok(Err(without(why)));
        };
        let mut organizations = organizations(program);
        if organizations.is_none() && user.is_there() && !self.has_token {
            user.tell("Signing in to flyctl first.");
            // It opens the browser, and has the terminal meanwhile.
            let login = Command::new(program).args(["auth", "login"]).status();
            if login.is_ok_and(|status| status.success()) {
                organizations = self::organizations(program);
            }
        }
        let organization = match (&self.organization, organizations) {
            // It may be allowed to make a token and not to list anything.
            (Some(chosen), _) => chosen.clone(),
            (None, None) => {
                let why =
                    "flyctl did not tell your organizations; sign in with `flyctl auth login`";
                return Ok(Err(without(why.to_owned())));
            }
            (None, Some(all)) => choose(&all, user)?,
        };
        let made = said(
            program,
            &[
                "tokens",
                "create",
                "sprites",
                "--org",
                &organization,
                "--name",
                CALLED,
            ],
        );
        // An older one shows how it is used instead.
        if let Some(token) = made.as_deref().map(str::trim).filter(|it| is_token(it)) {
            return Ok(Ok((token.to_owned(), organization)));
        }
        let help = said(program, &["tokens", "create", "sprites", "--help"]);
        let why = if help.is_some_and(|help| help.contains("--name-prefix")) {
            format!("flyctl did not make a token for the organization {organization}")
        } else {
            "This flyctl is too old to make a token for Sprites; `flyctl version upgrade` brings a \
             newer one"
                .to_owned()
        };
        Ok(Err(Instead {
            why,
            organization: Some(organization),
        }))
    }
}

/// Whether this can be a token at all.
pub fn is_token(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_graphic())
}

/// What it prints when it succeeds. Its errors are not repeated, as they might hold a secret.
fn said(program: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .env("FLY_NO_UPDATE_CHECK", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The names of the user's organizations, by what `flyctl` calls them. Nothing when nobody is signed
/// in, or when it cannot tell.
fn organizations(program: &Path) -> Option<BTreeMap<String, String>> {
    let listed = said(program, &["orgs", "list", "--json"])?;
    let all: BTreeMap<String, String> = serde_json::from_str(&listed).ok()?;
    (!all.is_empty()).then_some(all)
}

/// The only organization, or the one that the user chooses.
fn choose(all: &BTreeMap<String, String>, user: &mut dyn User) -> Result<String, String> {
    if let (1, Some(only)) = (all.len(), all.keys().next()) {
        return Ok(only.clone());
    }
    if !user.is_there() {
        let all: Vec<_> = all.keys().map(String::as_str).collect();
        return Err(format!(
            "choose an organization with FLY_ORG=NAME: {}",
            all.join(", ")
        ));
    }
    for (number, (id, name)) in (1..).zip(all) {
        // Others may have chosen it.
        let name = name.replace(char::is_control, "");
        user.tell(&format!("{number}. {name} ({id})"));
    }
    let question = format!("Which organization? [1-{}] ", all.len());
    while let Some(answer) = user.ask(&question) {
        let chosen = answer.trim().parse::<usize>().ok();
        let chosen = chosen.and_then(|number| all.keys().nth(number.checked_sub(1)?));
        if let Some(chosen) = chosen.or_else(|| all.keys().find(|id| *id == answer.trim())) {
            return Ok(chosen.clone());
        }
    }
    Err("no organization was chosen".to_owned())
}
