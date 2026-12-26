//! What GitHub's runners can do beyond being created and deleted.
use super::{Failure, Github, MOST_MINUTES, UNSUPPORTED, WORKFLOW_FILE, run_id};
use bcode_machine_models::{
    Ability, AccountCheck, ActionRequest, MachineAbility, MachineAction, MachineChoice,
    MachineCommand, MachineParameter, Offers,
};
use serde::Deserialize;

impl Github {
    /// What can be done, with the chosen repositories. As `describe`, it sends no request.
    pub fn offers(&self) -> Offers {
        let told = |missing: Option<&str>| MachineAbility {
            missing: missing.map(str::to_owned),
            limit: None,
            longest_seconds: None,
            loses: None,
        };
        let nothing = Some(
            "a GitHub runner keeps nothing once it is off; delete it and create another, or go on \
             with its work with `bcode machine continue`",
        );
        let create = MachineAbility {
            limit: Some("GitHub ends every runner after six hours".to_owned()),
            longest_seconds: Some(MOST_MINUTES * 60),
            ..told(None)
        };
        let abilities = [
            (Ability::Check, None),
            (Ability::SignIn, None),
            (Ability::Logs, None),
            (Ability::Start, nothing),
            (Ability::Stop, nothing),
            (Ability::Kept, nothing),
            (Ability::Snapshots, nothing),
            (Ability::Recover, nothing),
            (Ability::Copy, Some("a GitHub runner cannot be copied")),
            (
                Ability::Extend,
                Some("a GitHub runner's time is set when it is created"),
            ),
            (
                Ability::Rename,
                Some("a GitHub runner's name is set when it is created"),
            ),
            (
                Ability::Usage,
                Some("GitHub counts the minutes of the whole account, not of one runner"),
            ),
            (
                Ability::SignOut,
                Some(
                    "the sign-in is that of the gh command, which your other work uses too; \
                     the action forget-repository stops the use of a repository",
                ),
            ),
        ];
        let abilities = abilities.map(|(ability, missing)| (ability.id(), told(missing)));
        let abilities = abilities
            .into_iter()
            .chain([(Ability::Create.id(), create)]);
        let saved = self.saved();
        let places = saved.as_ref().ok().and_then(|saved| saved.usable().ok());
        Offers {
            abilities: abilities.map(|(id, told)| (id.to_owned(), told)).collect(),
            sizes: [
                ("ubuntu-24.04", "Linux, the usual one"),
                ("ubuntu-24.04-arm", "Linux on ARM"),
                ("macos-15", "macOS on Apple silicon"),
            ]
            .map(|(value, about)| choice(value, Some(about)))
            .into(),
            places: places
                .unwrap_or_default()
                .iter()
                .map(|repository| choice(repository, None))
                .collect(),
            actions: actions(),
        }
    }

    /// Ask GitHub who is signed in, and for the workflow of every repository.
    pub fn check(&self) -> Result<AccountCheck, Failure> {
        #[derive(Deserialize)]
        struct User {
            login: String,
        }
        let saved = self.saved()?;
        let mut problems = saved.problems();
        let user = self.gh_as(None, &["api", "user"], None);
        let user = user.and_then(|text| super::parsed::<User>(&text));
        let account = match user {
            Ok(user) => Some(user.login),
            Err(failure) => {
                problems.push(failure.message);
                None
            }
        };
        match saved.usable() {
            Err(failure) => problems.push(failure.message),
            Ok(repositories) => {
                for repository in repositories {
                    let path = format!("/contents/{}", super::WORKFLOW_PATH);
                    let asked = self.call(repository, &path, "GET", None);
                    let failure = asked.err();
                    problems.extend(
                        failure.map(|failure| self.without_workflow(repository, failure).message),
                    );
                }
            }
        }
        Ok(AccountCheck { account, problems })
    }

    /// The scope lets it add the workflow to a repository.
    pub fn sign_in(&self, token: bool) -> MachineCommand {
        let words: &[&str] = if token {
            &["auth", "login", "--hostname", "github.com", "--with-token"]
        } else {
            &[
                "auth",
                "login",
                "--hostname",
                "github.com",
                "--scopes",
                "workflow",
            ]
        };
        MachineCommand {
            program: self.gh.display().to_string(),
            args: words.iter().map(|word| (*word).to_owned()).collect(),
        }
    }

    /// The steps of a run and, once it ended, what it wrote: the last so many lines of that.
    pub fn logs(&self, id: &str, lines: u32) -> Result<Vec<String>, Failure> {
        #[derive(Deserialize)]
        struct Jobs {
            jobs: Vec<Job>,
        }
        #[derive(Deserialize)]
        struct Job {
            #[serde(default)]
            steps: Vec<Step>,
        }
        #[derive(Deserialize)]
        struct Step {
            name: String,
            status: String,
            #[serde(default)]
            conclusion: Option<String>,
        }
        let (repository, run) = self.find(id)?;
        let number = run_id(id)?.to_string();
        let jobs: Jobs = self.get_json(&repository, &format!("/actions/runs/{number}/jobs"))?;
        let steps = jobs.jobs.into_iter().flat_map(|job| job.steps);
        let mut told: Vec<_> = steps
            .map(|step| {
                let result = step
                    .conclusion
                    .map_or_else(String::new, |it| format!(", {it}"));
                format!("{}: {}{result}", step.name, step.status)
            })
            .collect();
        let most = usize::try_from(lines).unwrap_or(usize::MAX);
        if run.status == "completed" {
            let args = ["run", "view", &number, "--repo", &repository, "--log"];
            // GitHub deletes logs after a while, which is no reason to tell nothing.
            let log = self.gh(&repository, &args, None).unwrap_or_default();
            told.extend(log.lines().map(str::to_owned));
        }
        Ok(told.split_off(told.len().saturating_sub(most)))
    }

    pub fn act(&self, request: &ActionRequest) -> Result<String, Failure> {
        let argument = |name: &str| request.arguments.get(name).map(String::as_str);
        let repository = argument("repository").unwrap_or_default();
        match &*request.action {
            "add-repository" => {
                let added = self.init(repository, argument("account"))?;
                Ok(if added {
                    format!("{repository} is in use, with a new workflow {WORKFLOW_FILE}")
                } else {
                    format!("{repository} is in use, with the workflow that it had")
                })
            }
            "forget-repository" => Ok(self.forget(repository)?.map_or_else(
                || "no repository is in use now".to_owned(),
                |usual| format!("new machines use {usual}, unless they name another"),
            )),
            _ => Err(Failure::new(UNSUPPORTED, "there is no such action")),
        }
    }
}

fn choice(value: &str, about: Option<&str>) -> MachineChoice {
    MachineChoice {
        value: value.to_owned(),
        label: None,
        about: about.map(str::to_owned),
    }
}

fn actions() -> Vec<MachineAction> {
    let parameter = |id: &str, title: &str, required| MachineParameter {
        id: id.to_owned(),
        title: title.to_owned(),
        about: None,
        options: Vec::new(),
        required,
    };
    let repository = || parameter("repository", "Repository, as OWNER/REPOSITORY", true);
    vec![
        MachineAction {
            id: "add-repository".to_owned(),
            title: "Use a repository's runners".to_owned(),
            about: Some(
                "Commits the machine workflow to its default branch, unless it has one, and makes \
                 it the usual place for machines"
                    .to_owned(),
            ),
            parameters: vec![
                repository(),
                parameter("account", "Account of gh to use for it", false),
            ],
            loses: None,
            of_machine: false,
        },
        MachineAction {
            id: "forget-repository".to_owned(),
            title: "Stop using a repository".to_owned(),
            about: Some("Its workflow stays".to_owned()),
            parameters: vec![repository()],
            loses: Some("the way to its machines, which run on until their time is up".to_owned()),
            of_machine: false,
        },
    ]
}
