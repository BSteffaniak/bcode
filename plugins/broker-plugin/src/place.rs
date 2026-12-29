//! Where a broker can run, and how it is reached there.
//!
//! This computer and every machine of `bcode machine` are used in one way, through a shell. A
//! service has a plugin that serves `broker-place/v1`.
use crate::{
    at::{MARK, Told},
    keeper::last_line,
    keys::DEFAULT,
    plugins::{Plugins, printable},
    record::Placed,
    settings::Wanted,
};
use bcode_broker_models::{
    PlaceApplyRequest, PlaceCost, PlaceFile, PlacePlan, PlacePlanRequest, PlaceReachRequest,
    PlaceRequest, PlaceState, place, place::client as api,
};
use bcode_machine_models::{
    MachineCommandRequest, MachineRequest, MachineState, contract, contract::client as machines,
    sleep,
};
use bcode_machines_plugin::there::{login, quote, release_script};
use serde_json::Value;
use std::{collections::BTreeMap, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    process::Command,
};

/// Where a service's command keeps what is the broker's.
const AT_SERVICE: &str = "\"$HOME/broker\"";

/// Ends a shell with what is missing, in one line, where Bcode cannot run a broker or lead to one. The
/// number of a version does not tell: a release and a later build can have the same.
pub const HAS_BROKER: &str = "command -v bcode >/dev/null 2>&1 || { \
    echo 'there is no Bcode on it. Install it with `bcode machine setup`' >&2; exit 1; }; \
    bcode broker at --help >/dev/null 2>&1 || { \
    echo \"its Bcode, $(bcode --version 2>/dev/null </dev/null | head -n 1), has no \\`bcode broker\\`. \
A newer build has it, also of the same version: set \\`bcode\\` in the settings of machines to one for that \
system, then use \\`bcode machine setup\\`\" >&2; exit 1; }";

/// A program that runs shell command lines somewhere, given as one more argument.
#[derive(Clone, Debug)]
pub struct Reach {
    pub program: String,
    pub arguments: Vec<String>,
}

/// A place with what reaches plugins.
pub struct Place<'a> {
    pub plugins: &'a Plugins,
    pub placed: &'a Placed,
}

/// What the user agreed to pay for, at a service.
#[derive(Clone, Copy, Debug, Default)]
pub struct Agreed {
    /// To make one that is not there.
    pub make: bool,
    /// To make it something that costs another amount.
    pub cost: bool,
}

impl Agreed {
    /// A place that was planned just now, and is made.
    pub const NEW: Self = Self {
        make: true,
        cost: false,
    };
}

/// What became of a broker that was to run.
pub enum Applied {
    /// It is there, with what the user should know.
    Done(Option<String>),
    /// It is gone, and making it again may cost something.
    Missing,
    /// The settings ask for something that costs another amount. Nothing was changed.
    CostChanged,
}

/// The most that a broker answers, such as with everything that it hands over.
const MOST_OUTPUT: u64 = 16 * 1024 * 1024;
/// Ending a broker takes a minute at most. A place that is lost may never answer.
const RUN_LIMIT: Duration = Duration::from_mins(3);
/// How long a machine may take to download and install Bcode.
const UPDATE_LIMIT: Duration = Duration::from_mins(15);

/// Without what Bcode there puts before each failure of a command, as it is said here again.
fn cause(line: &str) -> &str {
    line.rsplit("plugin CLI command failed: ")
        .next()
        .unwrap_or(line)
}

/// Run what installs Bcode there, and end it when it takes too long.
async fn install(placed: &Placed, mut command: Command, limit: Duration) -> Result<(), String> {
    let failed = |why: &str| format!("Bcode could not be updated on {}{why}", placed.shown());
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| error.to_string())?;
    let status = tokio::time::timeout(limit, child.wait())
        .await
        .map_err(|_| failed(": it takes too long"))?
        .map_err(|error| error.to_string())?;
    status.success().then_some(()).ok_or_else(|| failed(""))
}

impl Place<'_> {
    /// The command that runs `bcode broker at` with these words there. No secret is among them.
    pub async fn at(&self, words: &[&str], terminal: bool) -> Result<Command, String> {
        let line = |bcode: &str| {
            let words: Vec<_> = words.iter().map(|word| quote(word)).collect();
            format!("{bcode} broker at {}", words.join(" "))
        };
        let (reach, line) = match self.placed {
            Placed::Here => {
                let mut command = Command::new(crate::at::program()?);
                command.args(["broker", "at"]).args(words);
                return Ok(command);
            }
            Placed::Machine { plugin_id, id, .. } => (
                machine_reach(self.plugins, plugin_id, id, terminal).await?,
                login(&line("bcode")),
            ),
            Placed::Service {
                plugin_id,
                name,
                account,
                ..
            } => {
                let request = PlaceReachRequest {
                    name: name.clone(),
                    account: account.clone(),
                    terminal,
                };
                let reach = (self.plugins)
                    .call::<api::ReachEndpoint>(plugin_id, &api::ReachRequest { request })
                    .await
                    .map_err(|error| printable(&error.message))?;
                let line = line("\"$HOME/.local/bin/bcode\"");
                (
                    Reach {
                        program: reach.program,
                        arguments: reach.args,
                    },
                    format!("exec {line} --directory {AT_SERVICE}"),
                )
            }
        };
        let mut command = Command::new(reach.program);
        command.args(reach.arguments).arg(line);
        Ok(command)
    }

    /// Run `bcode broker at` with these words there. Returns everything that it printed.
    pub async fn run(&self, words: &[&str], input: &[u8]) -> Result<Vec<u8>, String> {
        let mut child = self
            .at(words, false)
            .await?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| error.to_string())?;
        let (stdin, stdout, stderr) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let send = async {
            if let Some(mut stdin) = stdin {
                // A command that ends without reading its input reports its own failure.
                let _ = stdin.write_all(input).await;
            }
        };
        let answer = async {
            let mut answer = Vec::new();
            if let Some(stdout) = stdout {
                let mut stdout = stdout.take(MOST_OUTPUT);
                stdout.read_to_end(&mut answer).await?;
            }
            Ok::<_, std::io::Error>(answer)
        };
        let words = async {
            match stderr {
                Some(stderr) => last_line(stderr).await,
                None => None,
            }
        };
        let ended = async {
            let ((), answer, words) = tokio::join!(send, answer, words);
            Ok::<_, std::io::Error>((answer?, words, child.wait().await?))
        };
        let failed = |why: &str| format!("{}: {why}", self.placed.shown());
        let (answer, words, status) = tokio::time::timeout(RUN_LIMIT, ended)
            .await
            .map_err(|_| failed("it does not answer"))?
            .map_err(|error| failed(&error.to_string()))?;
        if status.success() {
            return Ok(answer);
        }
        Err(failed(words.as_deref().map_or("it failed", cause)))
    }

    async fn ask(&self, words: &[&str], input: &[u8]) -> Result<Value, String> {
        let output = self.run(words, input).await?;
        let output = String::from_utf8_lossy(&output);
        output
            .rsplit_once(MARK)
            .and_then(|(_, answer)| serde_json::from_str(answer).ok())
            .ok_or_else(|| format!("{}: unexpected answer", self.placed.shown()))
    }

    /// How the broker is there, by what its Bcode says.
    pub async fn state(&self) -> Result<Told, String> {
        if let Some((plugin_id, request)) = self.service() {
            let status = (self.plugins)
                .call::<api::StateEndpoint>(plugin_id, &api::StateRequest { request })
                .await
                .map_err(|error| printable(&error.message))?;
            if status.state != PlaceState::Running {
                let detail = status.detail.as_deref().map(printable);
                return Ok(Told {
                    installed: status.state != PlaceState::Missing,
                    detail: detail.or_else(|| {
                        (status.state == PlaceState::Starting).then(|| "it is starting".to_owned())
                    }),
                    ..Told::default()
                });
            }
        }
        let told = self.ask(&["state"], &[]).await?;
        serde_json::from_value(told).map_err(|error| error.to_string())
    }

    /// The plugin of a service, and what names the broker there.
    fn service(&self) -> Option<(&str, PlaceRequest)> {
        let Placed::Service {
            plugin_id,
            name,
            account,
            ..
        } = self.placed
        else {
            return None;
        };
        let request = PlaceRequest {
            name: name.clone(),
            account: account.clone(),
        };
        Some((plugin_id, request))
    }

    /// Have the broker run there as `wanted`, whether or not there is one. At a service, nothing that
    /// costs something else happens unless it was agreed to.
    pub async fn apply(&self, wanted: &Wanted, agreed: Agreed) -> Result<Applied, String> {
        let text = |wanted: &Wanted| serde_json::to_string(wanted).map_err(|it| it.to_string());
        let Placed::Service {
            plugin_id,
            name,
            account,
            choice,
            ..
        } = self.placed
        else {
            let answer = self.ask(&["install"], text(wanted)?.as_bytes()).await?;
            return Ok(Applied::Done(answer["note"].as_str().map(printable)));
        };
        // The user's own settings may hold a secret, and others can read what a service is given.
        let mut described = wanted.clone();
        described.extra = None;
        let request = PlaceApplyRequest {
            name: name.clone(),
            account: account.clone(),
            choice: choice.clone(),
            may_make: agreed.make,
            may_change_cost: agreed.cost,
            files: vec![
                PlaceFile {
                    name: "wanted.json".to_owned(),
                    text: text(&described)?,
                },
                PlaceFile {
                    name: "install.sh".to_owned(),
                    text: release_script(),
                },
            ],
            command: service_command(),
            listen: wanted.listen.clone(),
        };
        let status = (self.plugins)
            .call::<api::ApplyEndpoint>(plugin_id, &api::ApplyRequest { request })
            .await;
        match status {
            Ok(status) => Ok(Applied::Done(status.detail.as_deref().map(printable))),
            Err(error) if error.code == "place_missing" && !agreed.make => Ok(Applied::Missing),
            Err(error) if error.code == "place_cost_changed" && !agreed.cost => {
                Ok(Applied::CostChanged)
            }
            Err(error) => Err(printable(&error.message)),
        }
    }

    /// Give a broker that runs at a service the user's own settings, which are not in what the
    /// service was given. Everywhere else it has them.
    pub async fn give_extra(&self, wanted: &Wanted) -> Result<(), String> {
        if self.service().is_none() {
            return Ok(());
        }
        let extra = wanted.extra.as_deref().unwrap_or_default();
        self.ask(&["settings"], extra.as_bytes()).await.map(drop)
    }

    /// Have everything there that somebody needs to sign in. At a service, the broker runs already.
    pub async fn prepare(&self, wanted: &Wanted) -> Result<(), String> {
        if matches!(self.placed, Placed::Service { .. }) {
            return self.apply(wanted, Agreed::NEW).await.map(drop);
        }
        let text = serde_json::to_string(wanted).map_err(|error| error.to_string())?;
        self.ask(&["install", "--later"], text.as_bytes())
            .await
            .map(drop)
    }

    /// Start one that was stopped.
    pub async fn start(&self) -> Result<(), String> {
        match self.placed {
            Placed::Service { .. } => Ok(()),
            _ => self.ask(&["start"], &[]).await.map(drop),
        }
    }

    /// Install this version of Bcode there, where that is up to us. It may take long, so the broker
    /// should not be kept from others meanwhile.
    pub async fn update(&self) -> Result<(), String> {
        let Placed::Machine { plugin_id, id, .. } = self.placed else {
            // Here it is this one, and a service installs it as it starts.
            return Ok(());
        };
        let reach = machine_reach(self.plugins, plugin_id, id, false).await?;
        let mut command = Command::new(reach.program);
        command
            .args(reach.arguments)
            .arg(login(&format!("sh -c {}", quote(&release_script()))));
        install(self.placed, command, UPDATE_LIMIT).await
    }

    /// Whether the Bcode there would keep these keys. One that is too old drops those with a name of
    /// their own.
    pub async fn can_keep(&self, keys: &BTreeMap<String, Vec<String>>) -> Result<(), String> {
        let further: Vec<_> = (keys.iter())
            .flat_map(|(service, keys)| keys.iter().map(move |key| (service, key)))
            .filter(|(_, key)| *key != DEFAULT)
            .map(|(service, key)| format!("{service}/{key}"))
            .collect();
        if further.is_empty() {
            return Ok(());
        }
        self.run(&["order", "--help"], &[])
            .await
            .map(drop)
            .map_err(|error| {
                let further = further.join(", ");
                format!(
                    "{error}. The Bcode there seems too old to keep several keys for one service, so \
                     these would be lost: {further}. Install version {} or later there first",
                    env!("CARGO_PKG_VERSION")
                )
            })
    }

    pub async fn stop(&self) -> Result<(), String> {
        match self.placed {
            // Its own way to keep things running would start it again.
            Placed::Service { .. } => Ok(()),
            _ => self.ask(&["stop"], &[]).await.map(drop),
        }
    }

    pub async fn log(&self) -> Result<String, String> {
        let Some((plugin_id, request)) = self.service() else {
            let answer = self.ask(&["log"], &[]).await?;
            return Ok(printable(answer["log"].as_str().unwrap_or_default()));
        };
        let log = (self.plugins)
            .call::<api::LogEndpoint>(plugin_id, &api::LogRequest { request })
            .await
            .map_err(|error| printable(&error.message))?;
        Ok(printable(&log.lines.join("\n")))
    }

    /// End the broker there and delete everything of it, with what is signed in. Returns what the
    /// service still keeps for a while.
    pub async fn remove(&self) -> Result<Option<String>, String> {
        let Some((plugin_id, request)) = self.service() else {
            return self.ask(&["remove"], &[]).await.map(|_| None);
        };
        (self.plugins)
            .call::<api::RemoveEndpoint>(plugin_id, &api::RemoveRequest { request })
            .await
            .map(|removed| removed.left.as_deref().map(printable))
            .map_err(|error| printable(&error.message))
    }

    /// Give everything but renewed sign-ins from here to another place, without keeping any of it.
    pub async fn hand_over(&self, next: &Place<'_>) -> Result<(), String> {
        let handed = self.run(&["hand-over"], &[]).await?;
        next.ask(&["take-over"], &handed).await.map(drop)
    }
}

/// Installs this version once, and goes on with the one that is there when that fails.
fn service_command() -> String {
    let version = quote(env!("CARGO_PKG_VERSION"));
    format!(
        "bcode=\"$HOME/.local/bin/bcode\"; \
         if [ ! -x \"$bcode\" ] || [ \"$(cat \"$HOME/installed\" 2>/dev/null)\" != {version} ]; then \
         if sh \"$FILES/install.sh\"; then echo {version} >\"$HOME/installed\"; \
         elif [ ! -x \"$bcode\" ]; then exit 1; fi; fi; \
         exec \"$bcode\" broker at serve --directory {AT_SERVICE} --wanted \"$FILES/wanted.json\""
    )
}

/// What reaches a machine.
pub async fn machine_reach(
    plugins: &Plugins,
    plugin_id: &str,
    id: &str,
    terminal: bool,
) -> Result<Reach, String> {
    let request = MachineCommandRequest {
        id: id.to_owned(),
        terminal,
    };
    let command = plugins
        .look::<machines::ReachEndpoint>(plugin_id, &machines::ReachRequest { request })
        .await
        .map_err(|error| printable(&error.message))?;
    Ok(Reach {
        program: command.program,
        arguments: command.args,
    })
}

/// Whether a machine runs now. Asking wakes none.
pub async fn machine_runs(plugins: &Plugins, plugin_id: &str, id: &str) -> Result<bool, String> {
    let request = MachineRequest { id: id.to_owned() };
    plugins
        .look::<machines::GetEndpoint>(plugin_id, &machines::GetRequest { request })
        .await
        .map(|machine| machine.state == MachineState::Running)
        .map_err(|error| printable(&error.message))
}

/// A place for a broker, before there is one.
pub struct Found {
    pub placed: Placed,
    /// How it would be at a service, and who can read what it keeps there.
    pub plan: Option<(PlacePlan, String)>,
}

/// What making the broker at this service again would cost.
pub async fn cost_again(plugins: &Plugins, placed: &Placed) -> Option<PlaceCost> {
    let Placed::Service {
        plugin_id, choice, ..
    } = placed
    else {
        return None;
    };
    let request = PlacePlanRequest {
        choice: choice.clone(),
    };
    let request = api::PlanRequest { request };
    let plan = plugins.call::<api::PlanEndpoint>(plugin_id, &request);
    plan.await.ok()?.cost
}

/// The place that the user named, with its plan when it is a service.
pub async fn find(plugins: &Plugins, named: &str, choice: Option<&str>) -> Result<Found, String> {
    if matches!(named, "here" | "this-computer") {
        return Ok(Found {
            placed: Placed::Here,
            plan: None,
        });
    }
    for plugin_id in plugins.serving(place::INTERFACE_ID_STR) {
        let Ok(info) = plugins.call::<api::DescribeEndpoint>(plugin_id, &()).await else {
            continue;
        };
        if info.place_id != named {
            continue;
        }
        if let Some(problem) = info.problem {
            return Err(format!("{}: {}", info.display_name, printable(&problem)));
        }
        let request = PlacePlanRequest {
            choice: choice.map(str::to_owned),
        };
        let plan = plugins
            .call::<api::PlanEndpoint>(plugin_id, &api::PlanRequest { request })
            .await
            .map_err(|error| format!("{}: {}", info.display_name, printable(&error.message)))?;
        let placed = Placed::Service {
            plugin_id: plugin_id.to_owned(),
            place_id: info.place_id,
            display_name: printable(&info.display_name),
            name: plan.name.clone(),
            account: plan.account.clone(),
            choice: choice.map(str::to_owned),
        };
        return Ok(Found {
            placed,
            plan: Some((plan, printable(&info.secrets))),
        });
    }
    let placed = machine(plugins, named).await?;
    Ok(Found { placed, plan: None })
}

/// The machine that the user named, as `web` or `ssh/web`, when it can keep a broker.
async fn machine(plugins: &Plugins, named: &str) -> Result<Placed, String> {
    let (of, name) = named
        .split_once('/')
        .map_or((None, named), |(of, name)| (Some(of), name));
    let mut found = Vec::new();
    let mut silent = Vec::new();
    for plugin_id in plugins.serving(contract::INTERFACE_ID_STR) {
        let Ok(info) = plugins
            .call::<machines::DescribeEndpoint>(plugin_id, &())
            .await
        else {
            continue;
        };
        if of.is_some_and(|of| of != info.provider_id) || info.problem.is_some() {
            continue;
        }
        match plugins
            .call::<machines::ListMachinesEndpoint>(plugin_id, &())
            .await
        {
            Ok(list) => {
                let named = list.machines.into_iter().filter(|one| one.name == name);
                found.extend(named.map(|machine| (plugin_id, info.clone(), machine)));
            }
            Err(error) => silent.push(format!(
                "\n{}: {}",
                info.display_name,
                printable(&error.message)
            )),
        }
    }
    let (plugin_id, info, machine) = match found.len() {
        1 => found.remove(0),
        0 => {
            return Err(format!(
                "no place and no machine is called {named}; `bcode broker places` shows them{}",
                silent.concat()
            ));
        }
        _ => {
            let choices: Vec<_> = (found.iter())
                .map(|(_, info, machine)| format!("{}/{}", info.provider_id, machine.name))
                .collect();
            return Err(format!("which one: {}?", choices.join(", ")));
        }
    };
    let ends = if info.disposable {
        Some("it is gone once it is off")
    } else if machine.stops_at.is_some() {
        Some("it stops by itself after some time")
    } else if plugins.serves(plugin_id, sleep::INTERFACE_ID_STR) {
        Some("it sleeps when nobody uses it")
    } else {
        None
    };
    if let Some(reason) = ends {
        return Err(format!(
            "{named} does not stay on, as a broker needs: {reason}"
        ));
    }
    if machine.state != MachineState::Running {
        return Err(format!("{named} is not on or does not answer"));
    }
    let reach = machine_reach(plugins, plugin_id, &machine.id, false).await?;
    let has_it = Command::new(reach.program)
        .args(reach.arguments)
        .arg(login(HAS_BROKER))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let has_it = tokio::time::timeout(Duration::from_mins(1), has_it).await;
    let has_it = has_it
        .map_err(|_| format!("{named} did not answer"))?
        .map_err(|error| format!("{named}: {error}"))?;
    if !has_it.status.success() {
        let why = last_line(&*has_it.stderr).await;
        let why = why.unwrap_or_else(|| "it did not say whether it can run a broker".to_owned());
        return Err(format!("{named}: {why}"));
    }
    Ok(Placed::Machine {
        plugin_id: plugin_id.to_owned(),
        provider: info.provider_id,
        id: machine.id,
        name: machine.name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_update_that_hangs_ends() {
        let command = |line: &str| {
            let mut command = Command::new("sh");
            command.args(["-c", line]);
            command
        };
        let limit = Duration::from_mins(1);
        assert_eq!(
            install(&Placed::Here, command("exit 0"), limit).await,
            Ok(())
        );
        assert!(
            install(&Placed::Here, command("exit 1"), limit)
                .await
                .is_err()
        );
        let hangs = install(
            &Placed::Here,
            command("exec sleep 600"),
            Duration::from_millis(50),
        );
        let error = hangs.await.expect_err("it hangs");
        assert!(error.contains("too long"), "{error}");
    }
}
