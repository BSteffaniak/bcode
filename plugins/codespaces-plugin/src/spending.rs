//! GitHub's own stop, a budget that ends the use of Codespaces, which this leads the user to.
//!
//! GitHub lets programs see and make budgets of organizations only. For a personal account there is a
//! page, and nobody but the user knows what was set there.
use crate::{
    account::{remember_json, remembered},
    codespaces::Codespaces,
    gh::{Failure, LIMIT, UNSUPPORTED},
    place::is_owner,
};
use bcode_machine_models::{
    ActionRequest, LimitAnswer, LimitCheck, LimitFound, LimitQuestion, LimitRequest, LimitResult,
    LimitState, MachineAction, MachineChoice, MachineParameter,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const PAGE: &str = "https://github.com/settings/billing/budgets";
/// What to choose there, by the words of the page.
const STEPS: [&str; 5] = [
    "New budget",
    "Budget type: Product-level budget, and there Codespaces",
    "Budget: 0",
    "Select \"Stop usage when budget limit is reached\"; without it, GitHub only sends mails",
    "Create budget",
];
const COUNTS: &str = "A budget counts only what is used after it was made.";
/// What a budget of 0 means for an organization.
const NOBODY: &str = "nobody can use Codespaces at the cost of the organization until an \
    administrator changes the budget, as organizations have no free amount";
/// The action that leads there at any time, and the one for organizations.
const STOP: &str = "stop-at-free";
const BLOCK: &str = "block-for-organization";
/// The command that leads through it at any time.
const AGAIN: &str = "bcode machine limit codespaces";
/// Seconds until "not now" is over.
const LATER: i64 = 7 * 24 * 60 * 60;

/// What the user answered.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Said {
    Set,
    Later,
    Never,
}

#[derive(Deserialize, Serialize)]
struct Answer {
    said: Said,
    at: i64,
}

/// By account, as each has budgets of its own.
type Answers = BTreeMap<String, Answer>;

#[derive(Debug, Deserialize)]
struct Budget {
    #[serde(default, rename = "budget_scope")]
    scope: Option<String>,
    #[serde(default, rename = "budget_product_sku")]
    product: Option<String>,
    #[serde(rename = "budget_amount")]
    amount: f64,
    prevent_further_usage: bool,
}

impl Budget {
    /// Whether it is about Codespaces, or a part of what they use.
    fn is_ours(&self) -> bool {
        let sku = self.product.as_deref().unwrap_or_default();
        sku.to_ascii_lowercase().starts_with("codespaces")
    }

    /// Why it does not stop all that the organization would pay for Codespaces.
    fn wrong(&self) -> Vec<String> {
        let is = |told: &Option<String>, word: &str| {
            told.as_deref()
                .is_some_and(|told| told.eq_ignore_ascii_case(word))
        };
        let mut wrong = Vec::new();
        if !is(&self.product, "codespaces") {
            wrong.push("it is for a part of Codespaces only".to_owned());
        }
        if !is(&self.scope, "organization") {
            let scope = self.scope.as_deref().unwrap_or("something unknown");
            wrong.push(format!("it is for one {scope}, not for the organization"));
        }
        if self.amount > 0.0 {
            wrong.push(format!("its amount is ${}, not $0", self.amount));
        }
        if !self.prevent_further_usage {
            wrong.push("\"Stop usage\" is off, so GitHub only sends mails".to_owned());
        }
        wrong
    }

    fn told(&self) -> String {
        format!(
            "The budget for {} does not stop everything: {}",
            self.product.as_deref().unwrap_or("Codespaces"),
            self.wrong().join(", ")
        )
    }
}

/// Whether GitHub itself stops what would cost money.
enum Stop {
    Set,
    /// With what is wrong with each budget for Codespaces that there is.
    NotSet(Vec<String>),
    /// GitHub does not tell, and why.
    Unknown(String),
}

/// The organization that is meant, if any.
fn organization(name: Option<&str>) -> Result<Option<&str>, Failure> {
    match name {
        Some(name) if !is_owner(name) => {
            Err(Failure::new(UNSUPPORTED, "name an organization on GitHub"))
        }
        name => Ok(name),
    }
}

fn page_of(organization: &str) -> String {
    format!("https://github.com/organizations/{organization}/settings/billing/budgets")
}

fn set_for(account: &str) -> String {
    format!("GitHub shows a budget that stops Codespaces which {account} would pay for")
}

pub fn actions() -> Vec<MachineAction> {
    let choice = |value: &str, about: &str| MachineChoice {
        value: value.to_owned(),
        label: None,
        about: Some(about.to_owned()),
    };
    vec![
        MachineAction {
            id: STOP.to_owned(),
            title: "Let GitHub stop at the free amount too".to_owned(),
            about: Some("shows the page and what to choose there".to_owned()),
            parameters: vec![MachineParameter {
                id: "answer".to_owned(),
                title: "What you did".to_owned(),
                about: None,
                options: vec![
                    choice("done", "you set it on the page"),
                    choice("undone", "it is no longer set, so Bcode may ask again"),
                    choice("never", "Bcode does not ask again"),
                ],
                required: false,
            }],
            loses: None,
            of_machine: false,
        },
        MachineAction {
            id: BLOCK.to_owned(),
            title: "Let GitHub stop all Codespaces that an organization pays for".to_owned(),
            about: Some(format!(
                "makes a budget of 0 USD; for its administrators. {COUNTS}"
            )),
            parameters: vec![MachineParameter {
                id: "organization".to_owned(),
                title: "Organization".to_owned(),
                about: None,
                options: Vec::new(),
                required: true,
            }],
            loses: Some(NOBODY.to_owned()),
            of_machine: false,
        },
    ]
}

impl Codespaces {
    async fn login(&self) -> Result<String, Failure> {
        // That is remembered for a while, and is not there when costs are allowed.
        if let Ok(account) = self.account().await {
            return Ok(account.login);
        }
        Ok(self.user(LIMIT).await?.0.login)
    }

    fn answers(&self) -> Answers {
        remembered(&self.home.join("spending.json")).unwrap_or_default()
    }

    async fn note(&self, said: Option<Said>) -> Result<String, Failure> {
        let login = self.login().await?;
        let mut answers = self.answers();
        let at = Utc::now().timestamp();
        match said {
            Some(said) => answers.insert(login.clone(), Answer { said, at }),
            None => answers.remove(&login),
        };
        remember_json(&self.home.join("spending.json"), &answers);
        Ok(login)
    }

    /// Whether GitHub itself stops what this account would pay for Codespaces, the user's own
    /// without a name. All that is said about it comes from here.
    async fn github_stops(&self, organization: Option<&str>) -> Result<Stop, Failure> {
        let Some(organization) = organization else {
            // As of December 2026, GitHub's REST and GraphQL descriptions have budgets of
            // organizations and enterprises only.
            return Ok(Stop::Unknown(
                "GitHub lets no program see the budgets of a personal account".to_owned(),
            ));
        };
        let budgets = match self.budgets(organization).await {
            Err(failure) if matches!(failure.status, Some(403 | 404)) => {
                return Ok(Stop::Unknown(format!(
                    "GitHub shows the budgets of {organization} only to its administrators and \
                     billing managers, and gh may lack the right for it: {}",
                    failure.message
                )));
            }
            budgets => budgets?,
        };
        if budgets.iter().any(|one| one.wrong().is_empty()) {
            return Ok(Stop::Set);
        }
        Ok(Stop::NotSet(budgets.iter().map(Budget::told).collect()))
    }

    /// What is known of GitHub's own stop. What only the user can know is told as what they said.
    pub async fn spending_limit(&self, request: &LimitRequest) -> Result<LimitState, Failure> {
        if let Some(organization) = organization(request.account.as_deref())? {
            return self.limit_of(organization).await;
        }
        let told = |told: String| LimitState { told, ask: None };
        if !request.asked && (self.settings)()?.allow_paid {
            return Ok(told("`allow_paid` is set, so costs are allowed".to_owned()));
        }
        let login = self.login().await?;
        if matches!(self.github_stops(None).await?, Stop::Set) {
            return Ok(told(set_for(&login)));
        }
        let mut known = format!(
            "it is not known whether GitHub stops for {login} at the free amount; \
             `{AGAIN}` shows how"
        );
        let mut answered = false;
        if let Some(answer) = self.answers().get(&login) {
            answered = match answer.said {
                Said::Set | Said::Never => true,
                Said::Later => (0..LATER).contains(&(Utc::now().timestamp() - answer.at)),
            };
            if answer.said == Said::Set {
                let on = DateTime::from_timestamp(answer.at, 0).unwrap_or_default();
                known = format!(
                    "on {} you said it is set that GitHub stops for {login} at the free amount; \
                     Bcode cannot see that",
                    on.format("%Y-%m-%d")
                );
            }
        }
        if answered && !request.asked {
            return Ok(told(known));
        }
        Ok(LimitState {
            told: known,
            ask: Some(LimitQuestion {
                question: "Let GitHub stop at the free amount too?".to_owned(),
                about: vec![format!(
                    "Bcode counts itself what is free for {login}, and only GitHub can stop what \
                     Bcode does not see. Without a payment method it does that anyway. {COUNTS}"
                )],
                page: Some(PAGE.to_owned()),
                page_about: Some(format!("the budgets of {login} at GitHub")),
                steps: STEPS.map(str::to_owned).into(),
            }),
        })
    }

    async fn limit_of(&self, organization: &str) -> Result<LimitState, Failure> {
        let exist = match self.github_stops(Some(organization)).await? {
            Stop::Set => {
                return Ok(LimitState {
                    told: set_for(organization),
                    ask: None,
                });
            }
            Stop::Unknown(why) => {
                return Ok(LimitState {
                    told: why,
                    ask: None,
                });
            }
            Stop::NotSet(exist) => exist,
        };
        let there = !exist.is_empty();
        let steps = [
            "Edit the budget for Codespaces; if it is for a part of them only, make one instead: \
             New budget, Product-level budget, Codespaces",
            "Budget scope: the organization",
            "Budget: 0",
            "Select \"Stop usage when budget limit is reached\"",
            "Save it",
        ];
        Ok(LimitState {
            told: format!("GitHub does not stop Codespaces that {organization} pays for"),
            ask: Some(LimitQuestion {
                question: format!("Let GitHub stop all Codespaces that {organization} pays for?"),
                about: exist
                    .into_iter()
                    .chain([format!("With that, {NOBODY}. {COUNTS}")])
                    .collect(),
                page: there.then(|| page_of(organization)),
                page_about: there.then(|| format!("the budgets of {organization} at GitHub")),
                steps: (steps.iter().filter(|_| there))
                    .map(|step| (*step).to_owned())
                    .collect(),
            }),
        })
    }

    /// Look at GitHub whether it is set, or what the user has to look for there.
    pub async fn check_limit(&self, request: &LimitRequest) -> Result<LimitCheck, Failure> {
        let account = organization(request.account.as_deref())?;
        let login = match account {
            Some(organization) => organization.to_owned(),
            None => self.login().await?,
        };
        Ok(match self.github_stops(account).await? {
            Stop::Set => LimitCheck {
                found: LimitFound::Set,
                lines: vec![set_for(&login)],
                question: None,
            },
            Stop::NotSet(exist) if exist.is_empty() => LimitCheck {
                found: LimitFound::NotSet,
                lines: vec![format!("{login} has no budget for Codespaces")],
                question: None,
            },
            Stop::NotSet(lines) => LimitCheck {
                found: LimitFound::NotSet,
                lines,
                question: None,
            },
            Stop::Unknown(why) => LimitCheck {
                found: LimitFound::Unknown,
                lines: vec![
                    why,
                    "The page has to show a budget for Codespaces, of $0, with \"Stop usage\" on"
                        .to_owned(),
                ],
                question: Some("Is it on?".to_owned()),
            },
        })
    }

    pub async fn answer_limit(&self, request: &LimitAnswer) -> Result<LimitResult, Failure> {
        let (said, line) = match &*request.answer {
            "yes" => (
                Said::Set,
                "Noted that you set it. Bcode cannot see that, and goes on counting itself",
            ),
            "later" => (Said::Later, "Bcode asks again in a week at the earliest"),
            "never" => (Said::Never, "Bcode does not ask again"),
            _ => return Err(Failure::new(UNSUPPORTED, "there is no such answer")),
        };
        if let Some(organization) = organization(request.account.as_deref())? {
            // Bcode asks about one only when the user names it, so nothing has to be remembered.
            let lines = match said {
                Said::Set => vec![self.block(organization).await?],
                _ => Vec::new(),
            };
            return Ok(LimitResult { lines });
        }
        self.note(Some(said)).await?;
        Ok(LimitResult {
            lines: vec![format!("{line}; `{AGAIN}` leads there again")],
        })
    }

    pub async fn act(&self, request: &ActionRequest) -> Result<String, Failure> {
        let unsupported = |what: &str| Failure::new(UNSUPPORTED, what);
        let argument = |name: &str| request.arguments.get(name).map(String::as_str);
        match &*request.action {
            STOP => {
                let said = match argument("answer") {
                    None => return self.how_to_stop().await,
                    Some("done") => Some(Said::Set),
                    Some("never") => Some(Said::Never),
                    Some("undone") => None,
                    Some(_) => return Err(unsupported("there is no such answer")),
                };
                let login = self.note(said).await?;
                Ok(match said {
                    Some(Said::Set) => format!(
                        "noted that you set it for {login}; Bcode cannot see that, and goes on \
                         counting itself"
                    ),
                    Some(_) => "Bcode does not ask again".to_owned(),
                    None => "Bcode may ask again".to_owned(),
                })
            }
            BLOCK => {
                let name = organization(argument("organization"))?;
                let name = name.ok_or_else(|| unsupported("name an organization on GitHub"))?;
                let done = self.block(name).await?;
                Ok(format!("{done}\nIts budgets are at\n{}", page_of(name)))
            }
            _ => Err(unsupported("there is no such action")),
        }
    }

    async fn how_to_stop(&self) -> Result<String, Failure> {
        let login = self.login().await?;
        let steps = STEPS.iter().enumerate();
        let steps = steps.map(|(at, step)| format!("{}. {step}\n", at + 1));
        Ok(format!(
            "Open the budgets of {login} at GitHub in a browser, on any computer:\n{PAGE}\n\
             and choose:\n{}{COUNTS} Without a payment method GitHub stops anyway.\n\
             When it is done: `bcode machine action {STOP} answer=done`",
            steps.collect::<String>()
        ))
    }

    /// The budgets of an organization that are about Codespaces.
    async fn budgets(&self, organization: &str) -> Result<Vec<Budget>, Failure> {
        #[derive(Deserialize)]
        struct Page {
            budgets: Vec<Budget>,
            #[serde(default)]
            has_next_page: bool,
        }
        let mut all = Vec::new();
        for page in 1.. {
            let path = format!(
                "organizations/{organization}/settings/billing/budgets?per_page=100&page={page}"
            );
            let answer: Page = self.gh.get(&path).await?;
            let is_last = !answer.has_next_page || answer.budgets.is_empty();
            all.extend(answer.budgets.into_iter().filter(Budget::is_ours));
            if is_last {
                break;
            }
        }
        Ok(all)
    }

    /// Make a budget that stops what an organization would pay, where it has none, and look
    /// afterwards whether it is there. Tells in one line what came of it.
    async fn block(&self, organization: &str) -> Result<String, Failure> {
        match self.github_stops(Some(organization)).await? {
            Stop::Set => return Ok(set_for(organization)),
            Stop::Unknown(why) => return Err(Failure::failed(why)),
            Stop::NotSet(exist) if !exist.is_empty() => {
                return Ok(format!(
                    "{organization} has a budget already, which Bcode leaves as it is: {}",
                    exist.join("; ")
                ));
            }
            Stop::NotSet(_) => {}
        }
        let body = serde_json::json!({
            "budget_amount": 0,
            "prevent_further_usage": true,
            "budget_scope": "organization",
            "budget_type": "ProductPricing",
            "budget_product_sku": "codespaces",
            "budget_alerting": { "will_alert": false, "alert_recipients": [] },
        });
        let path = format!("organizations/{organization}/settings/billing/budgets");
        // Whatever it answers, only what is there afterwards counts.
        let made = self.gh.call("POST", &path, Some(&body), LIMIT).await;
        match (made, self.github_stops(Some(organization)).await) {
            (_, Ok(Stop::Set)) => Ok(format!("Made. {}. {COUNTS}", set_for(organization))),
            (Err(failure), _) => Err(failure),
            (Ok(_), _) => Err(Failure::failed(
                "GitHub took the budget, but does not show it".to_owned(),
            )),
        }
    }
}
