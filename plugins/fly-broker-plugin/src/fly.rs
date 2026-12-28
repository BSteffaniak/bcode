//! What is asked of `flyctl`.
use base64::Engine as _;
use bcode_broker_models::{
    PlaceApplyRequest, PlaceCommand, PlaceCost, PlaceInfo, PlaceLog, PlacePlan, PlaceReachRequest,
    PlaceRequest, PlaceState, PlaceStatus,
};
use rand::TryRngCore as _;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, process::Stdio, time::Duration};
use tokio::process::Command;

/// The settings of this plugin.
const PLUGIN: &str = "bcode.fly-broker";
/// All apps of this plugin begin with it, and it touches no others.
const PREFIX: &str = "bcode-broker-";
/// Has what the machine needs: a shell, `setpriv`, `curl` and certificates. Everything else comes
/// with the command. Bcode's releases are made for no newer system than this one.
///
/// This is `buildpack-deps:noble-curl` of December 2026, named by its content: what runs beside the
/// sign-ins must not change by itself.
const IMAGE: &str =
    "buildpack-deps@sha256:02a8f5c7f6c0ffcc3241a0eb1680adead4a96b9ddec0917a1b0ec0642333f8c7";
/// The usual machine, whose price is known.
const SIZE: &str = "shared-cpu-1x";
const MEMORY: &str = "512mb";
/// Tells on the machine which size the user agreed to. Nothing there reads it.
const AGREED: &str = "BCODE_AGREED_SIZE";
const START: &str = include_str!("start.sh");
const PORT: u16 = 8080;
/// Without a terminal, `flyctl` may wait for its service. A deployment takes minutes.
const ASK_LIMIT: Duration = Duration::from_secs(60);
const DEPLOY_LIMIT: Duration = Duration::from_mins(9);
/// Regions on every continent, of those that Fly.io has.
const REGIONS: [&str; 9] = [
    "iad", "ams", "fra", "lhr", "sjc", "ord", "gru", "sin", "syd",
];
/// Runs as `sh -c REACH flyctl APP [--pty] COMMAND`. The command arrives as Base64 text, which needs
/// no quotes on its way.
const REACH: &str = r#"fly=$0 app=$1; shift
pty=; if [ "$1" = --pty ]; then pty=--pty; shift; fi
command=$(printf %s "$1" | base64) && command=$(printf %s "$command" | tr -d '\n') || exit
[ -n "$command" ] || exit 126
FLY_NO_UPDATE_CHECK=1 exec "$fly" ssh console --app "$app" --quiet $pty --command "sh /broker/start.sh $command""#;

/// `[plugins.config."bcode.fly-broker"]`. Every setting is optional.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// The organization that pays for it. The only one, or the user's own otherwise.
    pub organization: Option<String>,
    /// Where it runs unless told otherwise.
    pub region: Option<String>,
    /// The size of its machine, as Fly.io calls it.
    pub size: Option<String>,
    /// Its memory, such as `512mb`.
    pub memory: Option<String>,
}

/// `flyctl` with the user's settings.
pub struct Fly {
    /// Where it may be, the first choice first.
    programs: Vec<PathBuf>,
    settings: Settings,
}

/// Why something was not done, with a code for programs.
#[derive(Debug)]
pub struct Refused {
    /// As the contract has them.
    pub code: &'static str,
    /// For the user.
    pub message: String,
}

impl From<String> for Refused {
    fn from(message: String) -> Self {
        Self {
            code: "fly_failed",
            message,
        }
    }
}

#[derive(Deserialize)]
struct Machine {
    state: String,
    #[serde(default)]
    config: Value,
}

impl Machine {
    /// The size that the user agreed to.
    fn agreed(&self) -> Option<&str> {
        self.config["env"][AGREED].as_str()
    }
}

fn is_word(word: &str) -> bool {
    !word.is_empty()
        && word.len() <= 63
        && (word.bytes()).all(|it| it.is_ascii_alphanumeric() || it == b'-')
}

fn is_ours(name: &str) -> Result<(), String> {
    if name.starts_with(PREFIX) && is_word(name) {
        Ok(())
    } else {
        Err(format!("{name:?} is no broker of Bcode at Fly.io"))
    }
}

/// The last line that `flyctl` complained with. It shows no token.
fn words(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let line = text.lines().rev().find(|line| !line.trim().is_empty());
    line.map_or("it failed", str::trim).to_owned()
}

impl Fly {
    /// The installed one.
    ///
    /// # Errors
    /// * The user's settings for it cannot be used
    pub fn installed() -> Result<Self, String> {
        // A repository must not say who pays, or for what.
        let config = bcode_machines_plugin::there::user_config()?;
        let settings = config.plugins.config.get(PLUGIN).cloned();
        let settings = settings.map_or_else(
            || Ok(Settings::default()),
            |settings| {
                settings.try_into().map_err(|error: toml::de::Error| {
                    format!("the settings of `{PLUGIN}`: {}", error.message())
                })
            },
        )?;
        // The installer leaves it to the user to extend the path.
        let installed = std::env::home_dir().map(|home| home.join(".fly/bin/flyctl"));
        let programs = ["flyctl", "fly"].map(PathBuf::from).into_iter();
        Ok(Self::new(programs.chain(installed).collect(), settings))
    }

    /// The first of these programs that is there.
    #[must_use]
    pub const fn new(programs: Vec<PathBuf>, settings: Settings) -> Self {
        Self { programs, settings }
    }

    fn command(program: &PathBuf, arguments: &[&str]) -> Command {
        let mut command = Command::new(program);
        command
            .args(arguments)
            .env("FLY_NO_UPDATE_CHECK", "1")
            // It would take the place of the organization that is asked about.
            .env_remove("FLY_ORG")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    fn program(&self) -> Result<&PathBuf, String> {
        let runs = |program: &&PathBuf| {
            let version = std::process::Command::new(program)
                .arg("version")
                .env("FLY_NO_UPDATE_CHECK", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            version.is_ok_and(|status| status.success())
        };
        self.programs.iter().find(runs).ok_or_else(|| {
            "install flyctl: `brew install flyctl`, or https://fly.io/docs/flyctl/install/"
                .to_owned()
        })
    }

    async fn run(&self, arguments: &[&str], limit: Duration) -> Result<Vec<u8>, String> {
        let output = Self::command(self.program()?, arguments).output();
        let output = tokio::time::timeout(limit, output)
            .await
            .map_err(|_| format!("`flyctl {}` does not end", arguments[0]))?
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(format!(
                "`flyctl {}`: {}",
                arguments[0],
                words(&output.stderr)
            ))
        }
    }

    async fn asked<T: DeserializeOwned>(&self, arguments: &[&str]) -> Result<T, String> {
        let answer = self.run(arguments, ASK_LIMIT).await?;
        serde_json::from_slice(&answer)
            .map_err(|_| format!("`flyctl {}`: unexpected answer", arguments[0]))
    }

    /// The names of the user's organizations.
    async fn organizations(&self) -> Result<BTreeMap<String, Value>, String> {
        self.asked(&["orgs", "list", "--json"]).await
    }

    async fn problem(&self) -> Option<String> {
        if let Err(problem) = self.program() {
            return Some(problem);
        }
        (self.organizations().await.err())
            .map(|error| format!("sign in with `flyctl auth login` ({error})"))
    }

    /// What it is, and whether it can be used now.
    pub async fn describe(&self) -> PlaceInfo {
        let usual = self.settings.region.as_deref();
        let choices = usual
            .into_iter()
            .chain(REGIONS.into_iter().filter(|region| Some(*region) != usual));
        PlaceInfo {
            place_id: "fly".to_owned(),
            display_name: "Fly.io".to_owned(),
            problem: self.problem().await,
            stays_up: "It is always on, on a small machine of its own.".to_owned(),
            secrets: "Fly.io and everybody in your organization there could read its sign-ins."
                .to_owned(),
            choices: choices.map(str::to_owned).collect(),
        }
    }

    async fn organization(&self) -> Result<String, String> {
        if let Some(organization) = &self.settings.organization {
            return Ok(organization.clone());
        }
        let all = self.organizations().await?;
        let only = (all.len() == 1).then(|| all.keys().next()).flatten();
        if let Some(only) = only {
            return Ok(only.clone());
        }
        if all.contains_key("personal") {
            return Ok("personal".to_owned());
        }
        let all: Vec<_> = all.keys().map(String::as_str).collect();
        Err(format!(
            "choose the organization that pays for it, as `organization` in \
             [plugins.config.\"{PLUGIN}\"]: {}",
            all.join(", ")
        ))
    }

    /// How a new one would be.
    ///
    /// # Errors
    /// The settings do not name one organization, or `flyctl` fails.
    pub async fn plan(&self, choice: Option<&str>) -> Result<PlacePlan, String> {
        let region = self.region(choice)?;
        let organization = self.organization().await?;
        let mut random = [0; 4];
        (rand::rngs::OsRng.try_fill_bytes(&mut random)).map_err(|error| error.to_string())?;
        let name = format!("{PREFIX}{:08x}", u32::from_be_bytes(random));
        let id = self.organization_id(&organization).await?;
        let (size, memory) = self.machine();
        let usual = (size, memory) == (SIZE, MEMORY);
        let price = if usual {
            "This is the list price, without traffic"
        } else {
            "What this size costs is at https://fly.io/docs/about/pricing/"
        };
        Ok(PlacePlan {
            address: Some(format!("https://{name}.fly.dev")),
            listen: format!("0.0.0.0:{PORT}"),
            cost: Some(PlaceCost {
                month: usual.then_some(3.5),
                currency: usual.then(|| "USD".to_owned()),
                about: Some(format!(
                    "It is a {size} machine with {memory} of memory that is always on in {region}, \
                     and 1 GB of storage. {price}; the organization {organization} pays it."
                )),
            }),
            account: Some(format!("{organization} {id}")),
            name,
        })
    }

    fn region(&self, choice: Option<&str>) -> Result<String, String> {
        let region = choice
            .or(self.settings.region.as_deref())
            .unwrap_or(REGIONS[0]);
        if is_word(region) {
            Ok(region.to_owned())
        } else {
            Err(format!("{region:?} is no region of Fly.io"))
        }
    }

    fn machine(&self) -> (&str, &str) {
        let (size, memory) = (
            self.settings.size.as_deref(),
            self.settings.memory.as_deref(),
        );
        (size.unwrap_or(SIZE), memory.unwrap_or(MEMORY))
    }

    /// What decides the price.
    fn size(&self) -> String {
        let (size, memory) = self.machine();
        format!("{size} {memory}")
    }

    /// What tells an organization from every other. Each account calls one of its own `personal`.
    async fn organization_id(&self, organization: &str) -> Result<String, String> {
        let shown: Value = self
            .asked(&["orgs", "show", organization, "--json"])
            .await?;
        let id = shown["ID"].as_str().filter(|id| !id.is_empty());
        id.map(str::to_owned)
            .ok_or_else(|| "`flyctl orgs`: unexpected answer".to_owned())
    }

    /// The organization of an account as it was planned, when `flyctl` sees that now.
    async fn seen(&self, account: Option<&str>) -> Result<String, String> {
        let (organization, id) = account
            .and_then(|account| account.split_once(' '))
            .ok_or("it is not known in which organization it is")?;
        match self.organization_id(organization).await {
            Ok(now) if now == id => Ok(organization.to_owned()),
            Ok(_) => Err(format!(
                "`flyctl` is signed in to another account than the one whose organization \
                 {organization} has it. Sign in to that one with `flyctl auth login`"
            )),
            Err(error) => Err(format!(
                "`flyctl` does not see the organization {organization} that has it ({error}). \
                 Sign in to its account with `flyctl auth login`"
            )),
        }
    }

    /// Whether there is an app of this name. One that is not listed is only gone when its
    /// organization can be seen.
    async fn exists(&self, name: &str, account: Option<&str>) -> Result<bool, Refused> {
        let apps: Vec<Value> = self.asked(&["apps", "list", "--json"]).await?;
        let called = |app: &Value| {
            ["Name", "name"]
                .iter()
                .any(|key| app[*key].as_str() == Some(name))
        };
        if apps.iter().any(called) {
            return Ok(true);
        }
        match self.seen(account).await {
            Ok(_) => Ok(false),
            Err(message) => Err(Refused {
                code: "place_unknown",
                message,
            }),
        }
    }

    fn description(&self, request: &PlaceApplyRequest) -> Result<String, String> {
        let encoded = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);
        let file =
            |path: String, text: &str| json!({ "guest_path": path, "raw_value": encoded(text) });
        let mut files = vec![
            file("/broker/start.sh".to_owned(), START),
            file("/broker/command".to_owned(), &request.command),
        ];
        for one in &request.files {
            let is_name = !one.name.starts_with('.')
                && !one.name.is_empty()
                && (one.name.bytes()).all(|it| it.is_ascii_alphanumeric() || b"-_.".contains(&it));
            if !is_name {
                return Err(format!("{:?} is no file name", one.name));
            }
            files.push(file(format!("/broker/files/{}", one.name), &one.text));
        }
        let port = request.listen.rsplit_once(':');
        let port: u16 = port
            .and_then(|(_, port)| port.parse().ok())
            .ok_or("it serves on no port")?;
        let (size, memory) = self.machine();
        toml::to_string(&json!({
            "app": request.name,
            "primary_region": self.region(request.choice.as_deref())?,
            "kill_signal": "SIGTERM",
            "kill_timeout": 60,
            // Never two at once, not even while it is replaced.
            "deploy": { "strategy": "immediate" },
            "build": { "image": IMAGE },
            "processes": { "app": "sh /broker/start.sh" },
            "files": files,
            "env": { AGREED: self.size() },
            "mounts": [{
                "source": "broker",
                "destination": "/data",
                "initial_size": "1gb",
                "processes": ["app"],
            }],
            "http_service": {
                "internal_port": port,
                "force_https": true,
                "auto_stop_machines": "off",
                "auto_start_machines": true,
                "min_machines_running": 1,
                "processes": ["app"],
                // Agents keep long answers open.
                "concurrency": { "type": "requests", "soft_limit": 200, "hard_limit": 500 },
            },
            "restart": [{ "policy": "always", "processes": ["app"] }],
            "vm": [{
                "size": size,
                "memory": memory,
                "processes": ["app"],
            }],
        }))
        .map_err(|error| error.to_string())
    }

    /// Make it, or change one that is there.
    ///
    /// # Errors
    /// `flyctl` is missing or fails, or it would cost something that may not be.
    pub async fn apply(&self, request: &PlaceApplyRequest) -> Result<PlaceStatus, Refused> {
        is_ours(&request.name)?;
        let description = self.description(request)?;
        let exists = (self.exists(&request.name, request.account.as_deref())).await?;
        let machines = if exists {
            self.machines(&request.name).await?
        } else {
            Vec::new()
        };
        // A deployment would also make a machine for an app that has none.
        if !request.may_make && machines.is_empty() {
            return Err(Refused {
                code: "place_missing",
                message: format!("there is no {} at Fly.io any more", request.name),
            });
        }
        let size = self.size();
        if !request.may_change_cost && machines.iter().any(|one| one.agreed() != Some(&size)) {
            return Err(Refused {
                code: "place_cost_changed",
                message: format!("{} is of another size than {size}", request.name),
            });
        }
        if !exists {
            let organization = self.seen(request.account.as_deref()).await?;
            self.run(
                &["apps", "create", &request.name, "--org", &organization],
                ASK_LIMIT,
            )
            .await?;
        }
        // Only its user can read it.
        let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
        let file = directory.path().join("fly.toml");
        std::fs::write(&file, description).map_err(|error| error.to_string())?;
        let file = file.to_str().ok_or_else(|| "unsupported path".to_owned())?;
        // Two would replace each other's sign-ins.
        let arguments = [
            "deploy",
            "--app",
            &request.name,
            "--config",
            file,
            "--ha=false",
            "--yes",
        ];
        self.run(&arguments, DEPLOY_LIMIT).await?;
        let request = PlaceRequest {
            name: request.name.clone(),
            account: request.account.clone(),
        };
        self.state(&request).await
    }

    async fn machines(&self, name: &str) -> Result<Vec<Machine>, String> {
        self.asked(&["machine", "list", "--app", name, "--json"])
            .await
    }

    /// How it is.
    ///
    /// # Errors
    /// `flyctl` is missing or fails, with what it said.
    pub async fn state(&self, request: &PlaceRequest) -> Result<PlaceStatus, Refused> {
        let name = &request.name;
        is_ours(name)?;
        let none = |state, detail| Ok(PlaceStatus { state, detail });
        match self.exists(name, request.account.as_deref()).await {
            Ok(true) => {}
            Ok(false) => return none(PlaceState::Missing, None),
            Err(refused) if refused.code == "place_unknown" => {
                return none(PlaceState::Unknown, Some(refused.message));
            }
            Err(refused) => return Err(refused),
        }
        let machines = self.machines(name).await?;
        let states: Vec<_> = machines.iter().map(|one| &*one.state).collect();
        let state = if states.contains(&"started") {
            PlaceState::Running
        } else if states
            .iter()
            .any(|state| matches!(*state, "starting" | "created" | "replacing" | "restarting"))
        {
            PlaceState::Starting
        } else {
            PlaceState::Stopped
        };
        let detail = match states.len() {
            0 => Some("it has no machine yet".to_owned()),
            1 if state == PlaceState::Stopped => Some(format!("its machine is {}", states[0])),
            1 => None,
            _ => Some(
                "it has more than one machine, which would end each other's sign-ins".to_owned(),
            ),
        };
        Ok(PlaceStatus { state, detail })
    }

    /// How commands run there.
    ///
    /// # Errors
    /// The name is not that of a broker here.
    pub fn reach(&self, request: &PlaceReachRequest) -> Result<PlaceCommand, String> {
        is_ours(&request.name)?;
        let program = self.program()?.to_str().ok_or("unsupported path")?;
        let mut args: Vec<_> = ["-c", REACH, program, &request.name]
            .map(str::to_owned)
            .to_vec();
        if request.terminal {
            args.push("--pty".to_owned());
        }
        Ok(PlaceCommand {
            program: "sh".to_owned(),
            args,
        })
    }

    /// The end of its log.
    ///
    /// # Errors
    /// `flyctl` is missing or fails, with what it said.
    pub async fn log(&self, name: &str) -> Result<PlaceLog, String> {
        is_ours(name)?;
        let arguments = ["logs", "--app", name, "--no-tail"];
        let log = self.run(&arguments, ASK_LIMIT).await?;
        let log = String::from_utf8_lossy(&log);
        let lines: Vec<_> = log.lines().map(str::to_owned).collect();
        Ok(PlaceLog {
            lines: lines[lines.len().saturating_sub(100)..].to_vec(),
        })
    }

    /// Delete it with its volume. Returns whether there was one.
    ///
    /// # Errors
    /// `flyctl` is missing or fails, or it cannot tell whether there is one.
    pub async fn remove(&self, request: &PlaceRequest) -> Result<bool, Refused> {
        let name = &request.name;
        is_ours(name)?;
        if !self.exists(name, request.account.as_deref()).await? {
            return Ok(false);
        }
        self.run(&["apps", "destroy", name, "--yes"], DEPLOY_LIMIT)
            .await?;
        Ok(true)
    }
}
