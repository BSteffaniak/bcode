//! What boat.dev can do beyond turning machines on and off.
use super::{Boat, Failure, NOT_FOUND, SIGNED_OUT, UNSUPPORTED, checked, unix_seconds};
use bcode_machine_models::{
    Ability, AccountCheck, ActionRequest, KeptMachine, Machine, MachineAbility, MachineAction,
    MachineAmount, MachineChoice, MachineCommand, MachineParameter, MachineState, MachineUsage,
    Offers, OtherSizes, Snapshot, SnapshotState,
};
use serde::Deserialize;
use std::{
    fs::{File, TryLockError},
    sync::mpsc,
    time::{Duration, Instant},
};

/// Marks saved snapshots of machines by their names, as they have no labels.
const SNAPSHOT: &str = "machine-";
/// How long a stopped sandbox is kept at least, in seconds.
const KEPT: u64 = 14 * 86_400;
/// How long to wait for a snapshot before it is told to be on its way.
const SAVING: Duration = Duration::from_mins(2);
/// How long a sandbox may still be called stopped after it was turned on.
const TURNING_ON: Duration = Duration::from_mins(2);
/// The longest time until a sandbox stops by itself.
const LONGEST: u64 = 30 * 86_400;

/// What the service offers. It is the same for every account.
pub fn offers() -> Offers {
    let can = MachineAbility {
        missing: None,
        limit: None,
        longest_seconds: None,
        loses: None,
    };
    let timed = MachineAbility {
        limit: Some("a machine runs for up to 30 days, after which it can be extended".to_owned()),
        longest_seconds: Some(LONGEST),
        ..can.clone()
    };
    let with = |limit: &str| MachineAbility {
        limit: Some(limit.to_owned()),
        ..can.clone()
    };
    let losing = |loses: &str| MachineAbility {
        loses: Some(loses.to_owned()),
        ..can.clone()
    };
    let abilities = [
        (Ability::SetupDiskProbe, can.clone()),
        (Ability::Create, timed.clone()),
        (Ability::Start, timed.clone()),
        (Ability::Extend, timed),
        (Ability::Stop, can.clone()),
        (Ability::Copy, can.clone()),
        (Ability::Check, can.clone()),
        (Ability::SignIn, can.clone()),
        (
            Ability::SignOut,
            losing(
                "this computer's sign-in; the machines run on, but nothing here reaches them until \
                 you sign in again",
            ),
        ),
        (Ability::Rename, can.clone()),
        (
            Ability::Recover,
            losing(
                "programs that run there and, if its server is gone, what was written after the \
                 last copy of its disk",
            ),
        ),
        (Ability::Usage, can.clone()),
        (
            Ability::Logs,
            with("the commands of the last 24 hours, also of a stopped machine"),
        ),
        (
            Ability::Kept,
            with("a stopped machine is kept for at least 14 days; a snapshot stays until deleted"),
        ),
        (
            Ability::Snapshots,
            with("ten are free, each one more costs a little every day"),
        ),
    ];
    let abilities = abilities.map(|(ability, told)| (ability.id().to_owned(), told));
    Offers {
        abilities: abilities.into(),
        sizes: sizes(),
        places: Vec::new(),
        actions: actions(),
    }
}

fn choice(value: &str, about: &str) -> MachineChoice {
    MachineChoice {
        value: value.to_owned(),
        label: None,
        about: Some(about.to_owned()),
    }
}

fn sizes() -> Vec<MachineChoice> {
    vec![
        choice("default", "4 processors, 8 GB"),
        choice("small", "2 processors, 4 GB, at half the rate"),
        choice(
            "large",
            "8 processors, 16 GB, at twice the rate, on larger plans",
        ),
        choice(
            "xlarge",
            "16 processors, 32 GB, at 5.6 times the rate, on the largest plans",
        ),
    ]
}

fn actions() -> Vec<MachineAction> {
    let of_machine = |id: &str, title: &str, about: &str, parameters| MachineAction {
        id: id.to_owned(),
        title: title.to_owned(),
        about: Some(about.to_owned()),
        parameters,
        loses: None,
        of_machine: true,
    };
    let parameter = |id: &str, title: &str, options, required| MachineParameter {
        id: id.to_owned(),
        title: title.to_owned(),
        about: None,
        options,
        required,
    };
    vec![
        of_machine(
            "publish-port",
            "Give a port an address",
            "Makes a service that runs on the machine reachable at an HTTPS address",
            vec![
                parameter("port", "Port on the machine", Vec::new(), true),
                parameter(
                    "access",
                    "Who can open it",
                    vec![
                        choice(
                            "private",
                            "whoever has the whole address, which has a key in it",
                        ),
                        choice("public", "everybody"),
                    ],
                    false,
                ),
            ],
        ),
        of_machine(
            "desktop",
            "Open the desktop",
            "Tells the address that shows the machine's desktop in a browser. Keep it to yourself",
            Vec::new(),
        ),
    ]
}

/// The name of a snapshot at the service.
pub fn saved_name(name: &str) -> Result<String, Failure> {
    let valid = (1..=50).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    valid.then(|| format!("{SNAPSHOT}{name}")).ok_or_else(|| {
        Failure::new(
            "boat_failed",
            "the name of a snapshot here has up to 50 small letters, digits and dashes",
        )
    })
}

/// The saved snapshots in an answer, without those that are not of machines. It fails when one is
/// not understood: its name might be the one that somebody is about to use.
fn saved_snapshots(output: &str) -> Result<Vec<Snapshot>, Failure> {
    #[derive(Deserialize)]
    struct Page {
        saved: Vec<Saved>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Saved {
        name: String,
        #[serde(default)]
        source_sandbox_id: Option<String>,
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        size_bytes: Option<u64>,
        #[serde(default)]
        created_at: Option<String>,
    }
    let pages = serde_json::Deserializer::from_str(output).into_iter::<Page>();
    let pages: Vec<_> = pages
        .collect::<Result<_, _>>()
        .map_err(|_| Failure::unexpected())?;
    if pages.is_empty() {
        return Err(Failure::unexpected());
    }
    let mut found = Vec::new();
    for saved in pages.into_iter().flat_map(|page| page.saved) {
        let Some(name) = saved.name.strip_prefix(SNAPSHOT) else {
            continue;
        };
        let (state, unknown) = match saved.status.as_deref() {
            None | Some("ready") => (SnapshotState::Ready, None),
            Some("failed") => (SnapshotState::Failed, None),
            Some("saving") => (SnapshotState::Saving, None),
            Some(other) => (
                SnapshotState::Saving,
                Some(format!("boat calls it {other}")),
            ),
        };
        found.push(Snapshot {
            name: name.to_owned(),
            state,
            detail: saved.error.or(unknown),
            of: saved.source_sandbox_id,
            made_at: saved.created_at.as_deref().and_then(unix_seconds),
            bytes: saved.size_bytes,
        });
    }
    Ok(found)
}

impl Boat {
    pub(super) fn answer<T: serde::de::DeserializeOwned>(
        &self,
        args: &[&str],
    ) -> Result<T, Failure> {
        serde_json::from_str(&self.run(args)?).map_err(|_| Failure::unexpected())
    }

    pub fn check(&self) -> Result<AccountCheck, Failure> {
        let status: serde_json::Value = self.answer(&["status"])?;
        let account = &status["account"];
        let mut problems = Vec::new();
        if status["api"]["healthy"] == false {
            problems.push("the service says that it has trouble now".to_owned());
        }
        if account["signedIn"] == false {
            problems.push(SIGNED_OUT.to_owned());
        } else {
            // Being signed in does not mean that it may be used.
            problems.extend(self.list().err().map(|failure| failure.message));
        }
        let words = ["email", "plan"].map(|part| account[part].as_str());
        let words: Vec<_> = words.into_iter().flatten().collect();
        Ok(AccountCheck {
            account: (!words.is_empty()).then(|| words.join(", ")),
            problems,
        })
    }

    pub fn sign_in(&self, token: bool) -> MachineCommand {
        let mut args = vec!["login".to_owned(), "--no-update".to_owned()];
        if token {
            args.push("--key-stdin".to_owned());
        }
        MachineCommand {
            program: self.program.display().to_string(),
            args,
        }
    }

    pub fn sign_out(&self) -> Result<(), Failure> {
        self.run(&["logout"]).map(drop)
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<Machine, Failure> {
        if name.starts_with('-') {
            return Err(Failure::new("boat_failed", "that is no name"));
        }
        self.get(id)?;
        self.run(&["rename", id, name])?;
        self.get(id)
    }

    pub fn recover(&self, id: &str) -> Result<Machine, Failure> {
        self.get(id)?;
        self.run(&["recover", id])?;
        self.get(id)
    }

    /// Its hours are those of the usual size, as in the allowance.
    pub fn usage(&self, id: &str) -> Result<MachineUsage, Failure> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Usage {
            seconds: f64,
            dollars: f64,
            #[serde(default)]
            billing_multiplier: Option<f64>,
            #[serde(default)]
            seconds_per_dollar: Option<f64>,
        }
        self.get(id)?;
        let usage: Usage = self.answer(&["usage", id])?;
        let amounts = |hours: f64, dollars: Option<f64>| {
            let amount = |amount, unit: &str| MachineAmount {
                amount,
                unit: unit.to_owned(),
            };
            let dollars = dollars.map(|dollars| amount(dollars, "USD"));
            std::iter::once(amount(hours, "hours"))
                .chain(dollars)
                .collect()
        };
        let price = usage.seconds_per_dollar.filter(|seconds| *seconds > 0.0);
        Ok(MachineUsage {
            used: amounts(usage.seconds / 3600.0, Some(usage.dollars)),
            per_hour: usage.billing_multiplier.map_or_else(Vec::new, |rate| {
                amounts(rate, price.map(|seconds| rate * 3600.0 / seconds))
            }),
        })
    }

    /// The commands that ran, with what became of them.
    pub fn logs(&self, id: &str, lines: u32) -> Result<Vec<String>, Failure> {
        #[derive(Deserialize)]
        struct History {
            commands: Vec<Ran>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Ran {
            command: String,
            status: String,
            #[serde(default)]
            exit_code: Option<i64>,
            started_at: String,
        }
        self.get(id)?;
        let most = lines.clamp(1, 100).to_string();
        let history: History = self.answer(&["history", id, "--limit", &most])?;
        let lines = history.commands.into_iter().rev().map(|ran| {
            let code = ran
                .exit_code
                .map_or_else(String::new, |code| format!(" {code}"));
            let command = ran.command.lines().next().unwrap_or_default();
            format!("{} {}{code}: {command}", ran.started_at, ran.status)
        });
        Ok(lines.collect())
    }

    pub fn kept(&self) -> Result<Vec<KeptMachine>, Failure> {
        Ok(self
            .machines()?
            .into_iter()
            .filter(|sandbox| sandbox.state == "stopped")
            .filter_map(|sandbox| {
                Some(KeptMachine {
                    until: unix_seconds(sandbox.stopped_at.as_deref()?)? + KEPT,
                    id: sandbox.id,
                })
            })
            .collect())
    }

    pub fn snapshots(&self) -> Result<Vec<Snapshot>, Failure> {
        saved_snapshots(&self.run(&["snapshots", "--all"])?)
    }

    /// Have a name for a snapshot alone, among all processes of this computer, until the file is
    /// dropped. The file stays: another process may be about to lock it.
    fn alone_with(&self, saved: &str) -> Result<File, Failure> {
        let failed = |error: std::io::Error| {
            let path = self.saving.display();
            Failure::new("boat_failed", format!("could not write to {path}: {error}"))
        };
        std::fs::create_dir_all(&self.saving).map_err(failed)?;
        let path = self.saving.join(format!("{saved}.lock"));
        let file = File::create(path).map_err(failed)?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => Err(Failure::new(
                "boat_failed",
                "a snapshot with that name is being saved now",
            )),
            Err(TryLockError::Error(error)) => Err(failed(error)),
        }
    }

    /// Keep a machine's disk. The command waits until that is done, which may take minutes, and
    /// then goes on alone.
    pub fn save(&self, id: &str, name: &str) -> Result<Snapshot, Failure> {
        self.save_within(id, name, SAVING)
    }

    fn save_within(&self, id: &str, name: &str, limit: Duration) -> Result<Snapshot, Failure> {
        let saved = saved_name(name)?;
        self.get(id)?;
        let alone = self.alone_with(&saved)?;
        // The service would replace the old one.
        if self.snapshots()?.iter().any(|old| old.name == name) {
            return Err(Failure::new(
                "boat_failed",
                format!("there is already a snapshot called {name}"),
            ));
        }
        let (sender, receiver) = mpsc::channel();
        let (boat, of) = (self.clone(), id.to_owned());
        std::thread::spawn(move || {
            // Nobody may be waiting any more.
            let _ = sender.send(boat.run(&["snapshot", &of, &saved]).map(drop));
            drop(alone);
        });
        let state = match receiver.recv_timeout(limit) {
            Ok(done) => {
                done?;
                SnapshotState::Ready
            }
            Err(_) => SnapshotState::Saving,
        };
        Ok(Snapshot {
            name: name.to_owned(),
            state,
            detail: None,
            of: Some(id.to_owned()),
            made_at: None,
            bytes: None,
        })
    }

    pub fn delete_snapshot(&self, name: &str) -> Result<(), Failure> {
        match self.run(&["snapshot", "rm", &saved_name(name)?]) {
            Err(failure) if failure.code != NOT_FOUND => Err(failure),
            _ => Ok(()),
        }
    }

    pub fn act(&self, request: &ActionRequest) -> Result<String, Failure> {
        let refuse = |why: &str| Failure::new("boat_failed", why);
        let id = checked(request.id.as_deref().unwrap_or_default())?;
        self.get(id)?;
        let argument = |name: &str| request.arguments.get(name).map(String::as_str);
        match &*request.action {
            "publish-port" => {
                let port = argument("port").and_then(|port| port.parse::<u16>().ok());
                let port = port.filter(|port| *port > 0);
                let port = port.ok_or_else(|| refuse("a port is a number up to 65535"))?;
                let port = port.to_string();
                let access = match argument("access") {
                    None | Some("private") => "--private",
                    Some("public") => "--public",
                    Some(_) => return Err(refuse("access is private or public")),
                };
                self.address(&["host", id, &port, access], "url")
            }
            "desktop" => self.address(&["desktop", id], "viewerUrl"),
            _ => Err(Failure::new(UNSUPPORTED, "there is no such action")),
        }
    }

    /// The sizes that a machine can have after its next start, of those that the plan has. boat refuses
    /// a smaller one itself where what is on the disk does not fit.
    pub fn sizes_for(&self, id: &str) -> Result<OtherSizes, Failure> {
        let now = self.get(checked(id)?)?.size;
        let sizes = self.sizes()?.sizes.into_iter().map(|size| size.value);
        let sizes: Vec<_> = sizes.filter(|size| now.as_ref() != Some(size)).collect();
        let is_whole = super::placing::SIZES.iter().all(|(size, ..)| {
            now.as_deref() == Some(size) || sizes.iter().any(|known| known == size)
        });
        Ok(OtherSizes {
            now,
            sizes,
            why: (!is_whole).then(|| "the plan of the boat account has no others".to_owned()),
        })
    }

    /// Start a machine that is off with another size, for so many seconds.
    pub fn start_sized(&self, id: &str, size: &str, seconds: u64) -> Result<Machine, Failure> {
        let refuse = |why: &str| Failure::new("boat_failed", why);
        let machine = self.get(checked(id)?)?;
        if !super::placing::SIZES.iter().any(|known| known.0 == size) {
            return Err(refuse("there is no such size"));
        }
        if machine.state != MachineState::Stopped {
            return Err(refuse("stop it first"));
        }
        let seconds = seconds.to_string();
        self.run(&["resume", id, "--no-wait", "--type", size, "--ttl", &seconds])?;
        self.turned_on(id, TURNING_ON)?;
        self.get(id)
    }

    /// Wait until a machine that was turned on is no longer called stopped. Otherwise whoever asks
    /// next takes it for one that is off, while it runs and costs money.
    fn turned_on(&self, id: &str, limit: Duration) -> Result<(), Failure> {
        let started = Instant::now();
        loop {
            let found = self.get(id);
            if let Ok(machine) = &found
                && machine.state != MachineState::Stopped
            {
                return Ok(());
            }
            if started.elapsed() >= limit {
                let why = found.map_or_else(
                    |failure| format!("it cannot be asked for: {}", failure.message),
                    |_| "it is still stopped".to_owned(),
                );
                return Err(Failure::new(
                    "boat_failed",
                    format!(
                        "it was told to start, but after {} seconds {why}. It may start later and \
                         then runs until it is stopped; look with `bcode machine list`",
                        limit.as_secs()
                    ),
                ));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// An address in the answer to a command.
    fn address(&self, args: &[&str], key: &str) -> Result<String, Failure> {
        let output = self.run(args)?;
        let values = serde_json::Deserializer::from_str(&output).into_iter::<serde_json::Value>();
        values
            .flatten()
            .find_map(|value| value[key].as_str().map(str::to_owned))
            .ok_or_else(Failure::unexpected)
    }
}

#[cfg(all(test, unix))]
pub mod tests {
    use super::*;
    use crate::boat::tests::{calls, fake};
    use bcode_machine_contract_tests::{Given, Provider, check};
    use std::collections::BTreeMap;

    #[test]
    fn machines_support_the_setup_disk_probe() {
        assert!(
            offers().abilities[Ability::SetupDiskProbe.id()]
                .missing
                .is_none()
        );
    }

    /// Everything that is made has one identifier, and what is deleted is gone.
    pub const SERVICE: &str = r#"
gone() { echo '{"code":"not_found","error":"not found (404)"}'; exit 1; }
one() { printf '{"id":"%s","name":"%s","state":"%s","labels":{"machine":"managed","attempt":"%s"}}' "$1" "$2" "$3" "$4"; }
new() { one bx_new contract idle "$(cat "$0.new")"; }
attempt=
for word; do case "$word" in attempt=*) attempt=${word#*=};; esac; done
name=work; [ ! -e "$0.name" ] || name=$(cat "$0.name")
case "$1" in
info) case "$2" in
  bx_runs) echo "{\"sandbox\":$(one bx_runs "$name" idle)}";;
  bx_off) state=stopped; [ ! -e "$0.on" ] || state=idle
    echo "{\"sandbox\":$(one bx_off off $state)}";;
  bx_new) [ -e "$0.new" ] || gone; echo "{\"sandbox\":$(new)}";;
  *) gone;;
  esac;;
resume) touch "$0.on"; echo '{}';;
stop) [ "$2" != bx_off ] || rm -f "$0.on"; echo '{}';;
new|fork) printf %s "$attempt" >"$0.new"; echo '{"event":"created","id":"bx_new"}';;
delete) rm "$0.new";;
rename) [ "$2" != bx_runs ] || printf %s "$3" >"$0.name"; echo '{}';;
list)
  if [ -n "$attempt" ]; then
    # As the service does, whatever it finds then.
    if [ "$(cat "$0.new" 2>/dev/null)" = "$attempt" ]; then echo "{\"sandboxes\":[$(new)]}"; else echo '{"sandboxes":[]}'; fi
  else
    all="$(one bx_runs "$name" idle),$(one bx_off off stopped)"
    [ ! -e "$0.new" ] || all="$all,$(new)"
    echo "{\"sandboxes\":[$all]}"
  fi;;
status) echo '{"account":{"signedIn":true,"email":"a@example.com","plan":"pro"},"api":{"healthy":true}}';;
limits) echo '{"activeSandboxes":1,"maxActiveSandboxes":100,"planIncluded":{"vmHoursRemaining":3},
  "overagePrices":{"vmHourDollars":0.036},"machineTypes":[{"type":"small","available":true,"reason":null},
  {"type":"xlarge","available":false,"reason":"needs a larger plan"}]}';;
usage) echo '{"seconds":60,"dollars":0.1}';;
history) echo '{"commands":[]}';;
snapshots) echo '{"saved":[]}';;
snapshot) if [ "$2" = rm ]; then rm "$0.saved" 2>/dev/null || gone; else touch "$0.saved"; fi; echo '{}';;
*) echo '{}';;
esac"#;

    pub const GIVEN: Given<'_> = Given {
        running: "bx_runs",
        stopped: Some("bx_off"),
        gone: "bx_gone",
        may_be_hidden: false,
        address: None,
    };

    #[tokio::test]
    async fn it_does_what_every_provider_has_to() {
        let (boat, _directory) = fake(SERVICE);
        let plugin = std::sync::Arc::new(crate::BoatPlugin { boat });
        let provider = Provider::new(&plugin, crate::PLUGIN_MANIFEST)
            .with_offers(&plugin)
            .with_kind(&plugin)
            .with_account(&plugin)
            .with_care(&plugin)
            .with_snapshots(&plugin)
            .with_actions(&plugin)
            .with_allowances(&plugin)
            .with_sign_in(&plugin)
            .with_sizes(&plugin)
            .with_resize(&plugin)
            .with_room(&plugin)
            .with_attempts(&plugin);
        check(&provider, GIVEN).await;
    }

    const BOAT: &str = r#"
case "$1" in
info) case "$2" in
  bx_mine) state=stopped
    if [ -e "$0.seen" ]; then state=idle; elif [ -e "$0.on" ]; then touch "$0.seen"; fi
    echo '{"sandbox":{"id":"bx_mine","name":"work","state":"'$state'","stoppedAt":"2026-12-24T00:00:00Z","archiveAfter":"2026-12-24T00:00:01Z","labels":{"machine":"managed"}}}';;
  *) echo '{"code":"not_found","error":"not found (404)"}'; exit 1;;
  esac;;
list) echo '{"sandboxes":[
  {"id":"bx_mine","state":"stopped","stoppedAt":"2026-12-24T00:00:00Z","labels":{"machine":"managed"}},
  {"id":"bx_runs","state":"idle","labels":{"machine":"managed"}},
  {"id":"bx_other","state":"stopped","stoppedAt":"2026-12-24T00:00:00Z","labels":{}}]}';;
usage) echo '{"seconds":7200,"dollars":0.072,"billingMultiplier":2,"secondsPerDollar":100000}';;
history) echo '{"commands":[
  {"command":"make\u000amore","status":"exited","exitCode":2,"startedAt":"2026-12-24T00:00:02Z"},
  {"command":"ls","status":"running","startedAt":"2026-12-24T00:00:01Z"}]}';;
snapshots) echo '{"saved":[
  {"name":"machine-base","status":"ready","sourceSandboxId":"bx_mine","sizeBytes":7,"createdAt":"1970-01-01T00:01:00Z"},
  {"name":"personal","status":"ready","sourceSandboxId":"bx_other"}],"snapshots":[{"id":"snap_1"}]}';;
snapshot) [ "$3" != machine-slow ] || sleep 1; echo '{}';;
resume) touch "$0.on"; echo '{}';;
host) echo "{\"url\":\"https://x-$3.example/?_token=k\"}";;
recover) echo '{"code":"sandbox_asleep","error":"run `boat resume bx_mine`"}'; exit 1;;
*) echo '{}';;
esac"#;

    #[test]
    fn a_stopped_machine_tells_why_and_until_when_it_is_kept() {
        let (boat, _directory) = fake(BOAT);
        let machine = boat.get("bx_mine").expect("machine");
        assert_eq!(machine.detail.as_deref(), Some("its time was up"));
        let kept = boat.kept().expect("kept");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id, "bx_mine");
        assert_eq!(Some(kept[0].until), unix_seconds("2027-01-07T00:00:00Z"));
    }

    #[test]
    fn usage_and_history_are_told() {
        let (boat, _directory) = fake(BOAT);
        let usage = boat.usage("bx_mine").expect("usage");
        let told = |amounts: &[MachineAmount]| {
            let each = amounts.iter();
            let each = each.map(|one| format!("{:.3} {}", one.amount, one.unit));
            each.collect::<Vec<_>>()
        };
        assert_eq!(told(&usage.used), ["2.000 hours", "0.072 USD"]);
        assert_eq!(told(&usage.per_hour), ["2.000 hours", "0.072 USD"]);
        assert_eq!(
            boat.logs("bx_mine", 500).expect("log"),
            [
                "2026-12-24T00:00:01Z running: ls",
                "2026-12-24T00:00:02Z exited 2: make"
            ]
        );
    }

    #[test]
    fn only_snapshots_of_machines_are_seen_and_none_is_replaced() {
        let (boat, directory) = fake(BOAT);
        let snapshots = boat.snapshots().expect("snapshots");
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].name, "base");
        assert_eq!(snapshots[0].made_at, Some(60));
        boat.save("bx_mine", "base").expect_err("exists");
        boat.save("bx_mine", "Not This").expect_err("no name");
        let new = boat.save("bx_mine", "new").expect("saved");
        assert_eq!(new.state, SnapshotState::Ready);
        let moment = Duration::from_millis(10);
        let slow = boat.save_within("bx_mine", "slow", moment).expect("begun");
        assert_eq!(slow.state, SnapshotState::Saving);
        boat.delete_snapshot("base").expect("deleted");
        let calls = calls(&directory);
        let changes = calls.iter().filter(|call| call.starts_with("snapshot "));
        let changes: Vec<_> = changes.map(String::as_str).collect();
        assert!(changes.contains(&"snapshot bx_mine machine-new --json"));
        assert!(changes.contains(&"snapshot rm machine-base --json"));
        assert!(!changes.contains(&"snapshot bx_mine machine-base --json"));
    }

    #[test]
    fn a_name_that_may_be_taken_is_never_used() {
        for answer in [
            // Nothing that is known, or nothing at all.
            r#"echo '{"snapshots":[]}'"#,
            r#"echo '{"saved":{"machine-new":{}}}'"#,
            r#"echo '{"saved":[{"title":"machine-new"}]}'"#,
            "true",
        ] {
            let cases = format!("case \"$1\" in\nsnapshots) {answer};;");
            let (boat, directory) = fake(&BOAT.replace("case \"$1\" in", &cases));
            boat.save("bx_mine", "new").expect_err(answer);
            assert!(!calls(&directory).contains(&"snapshot bx_mine machine-new --json".to_owned()));
        }
        // On another page, and with a state that is not known.
        let pages = r#"case "$1" in
snapshots) echo '{"saved":[]}'; echo '{"saved":[{"name":"machine-new","status":"moving"}]}';;"#;
        let (boat, _directory) = fake(&BOAT.replace("case \"$1\" in", pages));
        let found = boat.snapshots().expect("snapshots");
        assert_eq!(found[0].state, SnapshotState::Saving);
        assert_eq!(found[0].detail.as_deref(), Some("boat calls it moving"));
        let failure = boat.save("bx_mine", "new").expect_err("taken");
        assert!(failure.message.contains("already a snapshot"));
    }

    #[test]
    fn two_that_save_with_one_name_do_not_both_do_it() {
        let (boat, directory) = fake(BOAT);
        let moment = Duration::from_millis(10);
        boat.save_within("bx_mine", "slow", moment).expect("begun");
        // As another process would have it.
        let other = &boat;
        let failure = other.save("bx_mine", "slow").expect_err("both");
        assert!(failure.message.contains("is being saved now"));
        other.save("bx_mine", "new").expect("another name");
        let calls = calls(&directory);
        let saves = calls.iter().filter(|call| call.contains("machine-slow"));
        assert_eq!(saves.count(), 1);
        // Afterwards it is free again; here the service still lists no such snapshot.
        let mut again = other.save("bx_mine", "slow");
        for _ in 0..100 {
            if again.is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            again = other.save("bx_mine", "slow");
        }
        again.expect("free");
    }

    #[test]
    fn refusals_say_what_to_do_here() {
        let (boat, _directory) = fake(BOAT);
        let failure = boat.recover("bx_mine").expect_err("asleep");
        assert!(failure.message.contains("bcode machine start"));
    }

    #[test]
    fn a_machine_that_stays_stopped_after_it_was_turned_on_is_an_error() {
        let (boat, _directory) = fake(BOAT);
        let moment = Duration::from_millis(10);
        let failure = boat.turned_on("bx_mine", moment).expect_err("stopped");
        assert!(failure.message.contains("still stopped"));
        let failure = boat.turned_on("bx_gone", moment).expect_err("gone");
        assert!(failure.message.contains("cannot be asked for"));
    }

    #[test]
    fn a_machine_that_is_off_starts_with_another_size() {
        let (boat, directory) = fake(BOAT);
        let start = |id: &str, size: &str| boat.start_sized(id, size, 3600);
        start("bx_mine", "--all").expect_err("no size");
        start("bx_other", "large").expect_err("not ours");
        // It was still stopped when it was asked for right afterwards.
        let state = start("bx_mine", "large").expect("started").state;
        assert_eq!(state, MachineState::Running);
        start("bx_mine", "small").expect_err("it runs");
        let resumed = "resume bx_mine --no-wait --type large --ttl 3600 --json";
        let calls = calls(&directory);
        let mut starts = calls.iter().filter(|call| call.starts_with("resume"));
        assert_eq!(starts.next().map(String::as_str), Some(resumed));
        assert_eq!(starts.next(), None);

        // Only what the plan has is offered.
        let limits = r#"case "$1" in
info) echo '{"sandbox":{"id":"bx_mine","name":"work","state":"stopped","type":"small","labels":{"machine":"managed"}}}';;
limits) echo '{"machineTypes":[{"type":"large","available":true},{"type":"xlarge","available":false}]}';;
esac"#;
        let (boat, _directory) = fake(limits);
        let told = boat.sizes_for("bx_mine").expect("told");
        assert_eq!(told.now.as_deref(), Some("small"));
        assert_eq!(told.sizes, ["default", "large"]);
        assert!(told.why.is_some());
    }

    #[test]
    fn own_actions_check_what_they_are_given() {
        let (boat, directory) = fake(BOAT);
        let act = |action: &str, id: &str, arguments: &[(&str, &str)]| {
            let arguments = arguments.iter();
            boat.act(&ActionRequest {
                action: action.to_owned(),
                id: Some(id.to_owned()),
                arguments: arguments
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                    .collect::<BTreeMap<_, _>>(),
            })
        };
        let address = act("publish-port", "bx_mine", &[("port", "80")]).expect("address");
        assert_eq!(address, "https://x-80.example/?_token=k");
        act("publish-port", "bx_mine", &[("port", "--public")]).expect_err("no port");
        act(
            "publish-port",
            "bx_mine",
            &[("port", "80"), ("access", "x")],
        )
        .expect_err("access");
        act("publish-port", "bx_other", &[("port", "80")]).expect_err("not ours");
        act("explode", "bx_mine", &[]).expect_err("unknown");
        let last = calls(&directory);
        let hosted = last.iter().filter(|call| call.starts_with("host"));
        assert_eq!(hosted.count(), 1);
    }
}
