//! The saved computers and the `ssh` command that reaches them.
use bcode_machine_models::{
    Ability, AccountCheck, Machine, MachineCommand, MachineCreateRequest, MachineProviderInfo,
    MachineState, Offers, existing_offers,
};
use bcode_machine_ssh::{Answer, Connection};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, PoisonError},
};

const NOT_FOUND: &str = "machine_not_found";
/// Keeps these identifiers apart from other providers'.
const ID_PREFIX: &str = "ssh-";

/// What `ssh -G` calls the settings that lead to one computer, and to one account there.
const PLACE: [&str; 6] = [
    "hostname",
    "hostkeyalias",
    "port",
    "proxycommand",
    "proxyjump",
    "user",
];

/// Why an operation failed.
#[derive(Debug)]
pub struct Failure {
    /// Stable identifier.
    pub code: &'static str,
    /// What happened, for the user.
    pub message: String,
}

impl Failure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Computer {
    name: String,
    /// What `ssh` is asked to connect to.
    address: String,
}

impl Computer {
    fn id(&self) -> String {
        format!("{ID_PREFIX}{}", self.name)
    }
}

/// The installed `ssh` command.
pub struct Ssh {
    program: PathBuf,
    /// Held while the saved computers change.
    saving: Mutex<()>,
}

impl Default for Ssh {
    fn default() -> Self {
        Self {
            program: "ssh".into(),
            saving: Mutex::default(),
        }
    }
}

impl Ssh {
    pub fn describe(&self) -> MachineProviderInfo {
        let installed = Command::new(&self.program)
            .arg("-V")
            .stdin(Stdio::null())
            .output()
            .is_ok_and(|output| output.status.success());
        MachineProviderInfo {
            provider_id: "ssh".to_owned(),
            display_name: "SSH".to_owned(),
            problem: (!installed).then(|| "install the ssh command".to_owned()),
            not_set_up: false,
            existing: true,
            no_copies: true,
            disposable: false,
        }
    }

    /// Whether each computer answers.
    pub fn check(&self, saved: &Path) -> Result<AccountCheck, Failure> {
        let computers = self.list(saved)?;
        let silent = computers.into_iter().filter(|computer| {
            computer.state != MachineState::Running || computer.detail.is_some()
        });
        let told = silent.map(|computer| {
            let detail = computer.detail.unwrap_or_else(|| "no answer".to_owned());
            format!("{}: {detail}", computer.name)
        });
        Ok(AccountCheck {
            account: None,
            problems: self.describe().problem.into_iter().chain(told).collect(),
        })
    }

    /// Its identifier is made of its name, so that it changes too.
    pub fn rename(&self, saved: &Path, id: &str, name: &str) -> Result<Machine, Failure> {
        self.change(saved, |computers| {
            if computers
                .iter()
                .any(|old| old.name == name && old.id() != id)
            {
                return Err(Failure::new("machine_exists", "that name is taken"));
            }
            find(computers, id)?;
            for computer in computers {
                if computer.id() == id {
                    name.clone_into(&mut computer.name);
                    break;
                }
            }
            Ok(())
        })?;
        self.get(saved, &format!("{ID_PREFIX}{name}"))
    }

    pub fn list(&self, saved: &Path) -> Result<Vec<Machine>, Failure> {
        let computers = load(saved)?;
        // At once, because each one that is off takes its whole time limit.
        Ok(std::thread::scope(|scope| {
            let asked: Vec<_> = computers
                .iter()
                .map(|computer| scope.spawn(|| self.machine(computer)))
                .collect();
            asked
                .into_iter()
                .filter_map(|machine| machine.join().ok())
                .collect()
        }))
    }

    pub fn get(&self, saved: &Path, id: &str) -> Result<Machine, Failure> {
        find(&load(saved)?, id).map(|computer| self.machine(computer))
    }

    pub fn add(&self, saved: &Path, request: &MachineCreateRequest) -> Result<Machine, Failure> {
        let Some(address) = &request.address else {
            return Err(Failure::new(
                "machine_unsupported",
                "SSH machines are computers you already have; use `bcode machine add ADDRESS`",
            ));
        };
        let computer = Computer {
            name: request.name.clone(),
            address: checked(address)?.to_owned(),
        };
        let machine = self.machine(&computer);
        if machine.state != MachineState::Running {
            return Err(Failure::new(
                "ssh_failed",
                machine
                    .detail
                    .unwrap_or_else(|| "it cannot be reached".to_owned()),
            ));
        }
        self.change(saved, |computers| {
            if computers.iter().any(|old| old.name == computer.name) {
                return Err(Failure::new("machine_exists", "that name is taken"));
            }
            computers.push(computer.clone());
            Ok(())
        })?;
        Ok(machine)
    }

    pub fn remove(&self, saved: &Path, id: &str) -> Result<(), Failure> {
        self.change(saved, |computers| {
            computers.retain(|computer| computer.id() != id);
            Ok(())
        })
    }

    pub fn reach(&self, saved: &Path, id: &str, terminal: bool) -> Result<MachineCommand, Failure> {
        let computers = load(saved)?;
        let computer = find(&computers, id)?;
        Ok(self.connection(computer).command(terminal))
    }

    /// Where its name leads now, which the identifier does not say. A computer that shows another key at
    /// the same place is refused by `ssh` itself.
    pub fn identity(&self, saved: &Path, id: &str) -> Result<String, Failure> {
        let computers = load(saved)?;
        let address = &find(&computers, id)?.address;
        // An address may be a name in the user's configuration, which can be given another place.
        let settings = Command::new(&self.program)
            .args(["-G", "--", address])
            .stdin(Stdio::null())
            .output();
        let settings = settings.ok().filter(|output| output.status.success());
        let settings = settings.map(|output| String::from_utf8_lossy(&output.stdout).into_owned());
        let settings = settings.unwrap_or_default();
        let is_place = |line: &&str| {
            let name = line.split(' ').next().unwrap_or_default();
            PLACE.iter().any(|one| name.eq_ignore_ascii_case(one))
        };
        let place: Vec<_> = settings.lines().filter(is_place).collect();
        Ok(if place.is_empty() {
            address.clone()
        } else {
            place.join(" ").replace(char::is_control, " ")
        })
    }

    fn connection(&self, computer: &Computer) -> Connection {
        Connection::new(&self.program, &computer.address)
    }

    /// The computer as it is now, which takes one connection.
    fn machine(&self, computer: &Computer) -> Machine {
        let asks = "asks for a password or confirmation";
        let (state, detail) = match self.connection(computer).ask("exit 0") {
            Answer::Ran(_) => (MachineState::Running, None),
            // It answered. A terminal can give it what it asks for.
            Answer::Asks | Answer::OtherHostKey => (MachineState::Running, Some(asks.to_owned())),
            Answer::Silent(reason) => (MachineState::Stopped, Some(reason)),
            Answer::NoProgram(reason) => (MachineState::Failed, Some(reason)),
        };
        Machine {
            id: computer.id(),
            name: computer.name.clone(),
            state,
            detail,
            stops_at: None,
            size: None,
        }
    }

    fn change(
        &self,
        saved: &Path,
        change: impl Fn(&mut Vec<Computer>) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let failed = |error: std::io::Error| {
            Failure::new(
                "ssh_failed",
                format!("could not save {}: {error}", saved.display()),
            )
        };
        let _saving = self.saving.lock().unwrap_or_else(PoisonError::into_inner);
        // Other processes save it too. The lock is a file of its own, because the list is replaced.
        if let Some(directory) = saved.parent() {
            // Whoever can write there can redirect the connections.
            bcode_confined_fs::create_private_dir_all(directory).map_err(failed)?;
        }
        let lock = File::create(saved.with_extension("lock")).map_err(failed)?;
        lock.lock().map_err(failed)?;
        loop {
            let before = std::fs::read(saved).ok();
            let mut computers = load(saved)?;
            change(&mut computers)?;
            // A `bmux machine` that does not know the lock may have saved it meanwhile.
            if store(saved, &computers, before.as_deref()).map_err(failed)? {
                return Ok(());
            }
        }
    }
}

/// What can be done with computers that are the user's own.
pub fn offers() -> Offers {
    existing_offers(&[
        (Ability::Check, None),
        (Ability::Rename, None),
        (
            Ability::Create,
            Some("these are computers you already have; use `bcode machine add ADDRESS`"),
        ),
        (
            Ability::SignIn,
            Some("the ssh command signs in with your own keys, as it does everywhere else"),
        ),
        (
            Ability::SignOut,
            Some("there is no sign-in; `bcode machine delete` takes a computer off the list"),
        ),
    ])
}

fn find<'a>(computers: &'a [Computer], id: &str) -> Result<&'a Computer, Failure> {
    computers
        .iter()
        .find(|computer| computer.id() == id)
        .ok_or_else(|| Failure::new(NOT_FOUND, "that computer is not one of your machines"))
}

/// An address that is one word and cannot be taken for an option.
fn checked(address: &str) -> Result<&str, Failure> {
    let valid = address.starts_with(|first: char| first.is_ascii_alphanumeric() || first == '[')
        && address
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.@:/[]%+".contains(&byte));
    valid.then_some(address).ok_or_else(|| {
        Failure::new(
            "ssh_failed",
            "an address is a name from ~/.ssh/config, user@host or ssh://user@host:port",
        )
    })
}

/// Where the computers are saved. `bmux machine` uses the same file, so both have the same ones.
pub fn saved_computers() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".local/share")))
        .map(|data| data.join("ssh-machines/computers.json"))
}

fn load(saved: &Path) -> Result<Vec<Computer>, Failure> {
    let unreadable = |error: String| {
        Failure::new(
            "ssh_failed",
            format!("could not read {}: {error}", saved.display()),
        )
    };
    match std::fs::read(saved) {
        Ok(text) => serde_json::from_slice(&text).map_err(|error| unreadable(error.to_string())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(unreadable(error.to_string())),
    }
}

/// Replace the list, unless it is no longer as it was `before`. Returns whether it was replaced.
fn store(saved: &Path, computers: &[Computer], before: Option<&[u8]>) -> std::io::Result<bool> {
    // `bmux machine` writes to `.new`.
    let new = saved.with_extension(format!("new-{}", std::process::id()));
    std::fs::write(&new, serde_json::to_vec_pretty(computers)?)?;
    if std::fs::read(saved).ok().as_deref() != before {
        std::fs::remove_file(new)?;
        return Ok(false);
    }
    std::fs::rename(new, saved)?;
    Ok(true)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use bcode_machine_contract_tests::{Given, Provider, check};
    use std::io::Write as _;

    /// An `ssh` that logs its arguments. `off` and `locked` refuse; others run the command.
    const SSH: &str = r#"#!/bin/sh
echo "$*" >>"$0.log"
if [ "$1" = -G ]; then
    [ ! -e "$0.config" ] || { echo "user me"; cat "$0.config"; exit; }
    exit 1
fi
while [ "$1" != -- ] && [ $# -gt 1 ]; do shift; done
case "$2" in
off) echo "warning" >&2; echo "ssh: connect to host off port 22: Operation timed out" >&2; exit 255;;
locked) echo "me@locked: Permission denied (publickey,password)." >&2; exit 255;;
esac
[ $# -lt 3 ] || exec sh -c "$3"
"#;

    fn fake() -> (Ssh, tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().expect("directory");
        let program = directory.path().join("ssh");
        // Another process writes it. A program this one is still writing cannot run, and programs
        // started by other tests meanwhile would keep it open.
        let mut writer = Command::new("sh")
            .args(["-c", r#"cat >"$0" && chmod 755 "$0""#])
            .arg(&program)
            .stdin(Stdio::piped())
            .spawn()
            .expect("shell");
        let mut input = writer.stdin.take().expect("input");
        input.write_all(SSH.as_bytes()).expect("script");
        drop(input);
        assert!(writer.wait().expect("shell").success());
        let saved = directory.path().join("state/computers.json");
        let ssh = Ssh {
            program,
            saving: Mutex::default(),
        };
        (ssh, directory, saved)
    }

    fn request(name: &str, address: Option<&str>) -> MachineCreateRequest {
        MachineCreateRequest {
            name: name.into(),
            copy_of: None,
            size: None,
            project: None,
            origin: None,
            address: address.map(str::to_owned),
            lifetime_seconds: 60,
        }
    }

    #[test]
    fn computers_are_saved_and_removed() {
        let (ssh, _directory, saved) = fake();
        assert_eq!(ssh.list(&saved).expect("none"), []);
        let machine = ssh
            .add(&saved, &request("big", Some("me@box")))
            .expect("added");
        assert_eq!(
            (&*machine.id, machine.state),
            ("ssh-big", MachineState::Running)
        );
        let again = ssh
            .add(&saved, &request("big", Some("other")))
            .expect_err("taken");
        assert_eq!(again.code, "machine_exists");
        assert_eq!(ssh.list(&saved).expect("one"), [machine]);
        ssh.remove(&saved, "ssh-big").expect("removed");
        ssh.remove(&saved, "ssh-big").expect("already removed");
        assert_eq!(
            ssh.get(&saved, "ssh-big").expect_err("gone").code,
            NOT_FOUND
        );
        assert!(ssh.reach(&saved, "ssh-big", true).is_err());
    }

    #[tokio::test]
    async fn it_does_what_every_provider_has_to() {
        let (ssh, _directory, saved) = fake();
        ssh.add(&saved, &request("one", Some("me@box")))
            .expect("added");
        let plugin = std::sync::Arc::new(crate::SshPlugin {
            ssh,
            saved: Some(saved),
        });
        let provider = Provider::new(&plugin, crate::PLUGIN_MANIFEST)
            .with_offers(&plugin)
            .with_kind(&plugin)
            .with_account(&plugin)
            .with_care(&plugin)
            .with_identity(&plugin);
        let given = Given {
            running: "ssh-one",
            stopped: None,
            gone: "ssh-gone",
            may_be_hidden: false,
            address: Some("me@other"),
        };
        check(&provider, given).await;
    }

    #[test]
    fn a_new_name_is_taken_only_once() {
        let (ssh, _directory, saved) = fake();
        for name in ["one", "two"] {
            ssh.add(&saved, &request(name, Some("me@box")))
                .expect("added");
        }
        assert!(ssh.rename(&saved, "ssh-one", "two").is_err());
        assert!(ssh.rename(&saved, "ssh-gone", "three").is_err());
        let machine = ssh.rename(&saved, "ssh-one", "three").expect("renamed");
        assert_eq!((&*machine.id, &*machine.name), ("ssh-three", "three"));
        let names = ssh.list(&saved).expect("two").into_iter();
        assert_eq!(
            names.map(|one| one.name).collect::<Vec<_>>(),
            ["three", "two"]
        );
        assert_eq!(ssh.check(&saved).expect("check").problems, [""; 0]);
    }

    #[test]
    fn a_name_for_another_computer_is_told_apart() {
        let (ssh, directory, saved) = fake();
        let add = |address| {
            let _ = ssh.remove(&saved, "ssh-desk");
            ssh.add(&saved, &request("desk", Some(address)))
                .expect("added");
            ssh.identity(&saved, "ssh-desk").expect("identity")
        };
        // An `ssh` that does not tell more.
        let mine = add("me@box");
        assert_ne!(add("friend@lap"), mine);
        assert_eq!(add("me@box"), mine);
        // A name in its configuration that leads elsewhere now.
        let config = directory.path().join("ssh.config");
        let mut places = Vec::new();
        for host in ["box", "lap"] {
            let config_text = format!("hostname {host}\ncompression no\nport 22\n");
            std::fs::write(&config, config_text).expect("configuration");
            places.push(ssh.identity(&saved, "ssh-desk").expect("identity"));
        }
        assert_eq!(
            places,
            [
                "user me hostname box port 22",
                "user me hostname lap port 22"
            ]
        );
        assert!(ssh.identity(&saved, "ssh-gone").is_err());
    }

    #[test]
    fn only_a_computer_that_answers_is_added() {
        let (ssh, directory, saved) = fake();
        let off = ssh
            .add(&saved, &request("a", Some("off")))
            .expect_err("off");
        assert_eq!(
            off.message,
            "ssh: connect to host off port 22: Operation timed out"
        );
        let locked = ssh
            .add(&saved, &request("b", Some("locked")))
            .expect("answers");
        assert_eq!(locked.state, MachineState::Running);
        assert!(locked.detail.expect("detail").contains("password"));
        assert!(ssh.add(&saved, &request("c", None)).is_err());
        let log = std::fs::read_to_string(directory.path().join("ssh.log")).expect("log");
        for address in ["-oProxyCommand=x", "a b", "", "a;b", "$(x)"] {
            assert!(
                ssh.add(&saved, &request("d", Some(address))).is_err(),
                "{address}"
            );
        }
        let after = std::fs::read_to_string(directory.path().join("ssh.log")).expect("log");
        assert_eq!(log, after, "a refused address was connected to");
    }

    #[test]
    fn commands_arrive_unchanged_with_their_input_and_result() {
        let (ssh, directory, saved) = fake();
        ssh.add(&saved, &request("big", Some("me@box")))
            .expect("added");
        let reached = ssh.reach(&saved, "ssh-big", false).expect("command");
        let run = |command: &str| {
            let mut child = Command::new(&reached.program)
                .args(&reached.args)
                .arg(command)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("run");
            child
                .stdin
                .take()
                .expect("input")
                .write_all(b"in")
                .expect("write");
            let output = child.wait_with_output().expect("wait");
            (
                output.status.code(),
                String::from_utf8(output.stdout).expect("text"),
            )
        };
        let large = "x".repeat(5000);
        for text in ["it's", r"a\\b\'c", "a\nb", "$HOME `id` \"q\" !1 %d", &large] {
            let quoted = text.replace('\'', r"'\''");
            assert_eq!(
                run(&format!("printf %s '{quoted}'")),
                (Some(0), text.to_owned())
            );
        }
        assert_eq!(run("cat; exit 3"), (Some(3), "in".to_owned()));

        let opened = ssh.reach(&saved, "ssh-big", true).expect("command");
        let status = Command::new(&opened.program).args(&opened.args).status();
        assert!(status.expect("shell").success());
        let log = std::fs::read_to_string(directory.path().join("ssh.log")).expect("log");
        assert_eq!(log.lines().last(), Some("-t -- me@box"));
    }

    #[test]
    fn a_command_that_did_not_run_does_not_succeed() {
        let (ssh, directory, saved) = fake();
        ssh.add(&saved, &request("big", Some("me@box")))
            .expect("added");
        let reached = ssh.reach(&saved, "ssh-big", false).expect("command");
        let ran = directory.path().join("ran");
        // Programs found first on one side only.
        let without = |name: &str, script: &str| {
            let programs = directory.path().join(name);
            std::fs::create_dir(&programs).expect("programs");
            std::os::unix::fs::symlink("/bin/sh", programs.join("sh")).expect("shell");
            for program in ["base64", "tr"] {
                let made = Command::new("sh")
                    .args([
                        "-c",
                        r#"printf '#!/bin/sh\n%s\n' "$1" >"$0" && chmod 755 "$0""#,
                    ])
                    .arg(programs.join(program))
                    .arg(if program == "base64" {
                        script
                    } else {
                        "exec /usr/bin/tr \"$@\""
                    })
                    .status();
                assert!(made.expect("shell").success());
            }
            Command::new(&reached.program)
                .args(&reached.args)
                .arg(format!("echo ran >'{}'", ran.display()))
                .env("PATH", format!("{}:/usr/bin:/bin", programs.display()))
                .status()
                .expect("run")
                .success()
        };
        let real = "/usr/bin/base64";
        assert!(!without("here", "exit 127"));
        assert!(!without(
            "there",
            &format!("[ $# = 0 ] || exit 127; exec {real}")
        ));
        assert!(!ran.exists());
        assert!(without("neither", &format!("exec {real} \"$@\"")));
        assert!(ran.exists());
    }

    #[test]
    fn computers_that_several_processes_save_are_all_kept() {
        let (_ssh, directory, saved) = fake();
        let ssh = || Ssh {
            program: directory.path().join("ssh"),
            saving: Mutex::default(),
        };
        // Each has its own lock within the process, as another process would.
        let add = |name: &str| ssh().add(&saved, &request(name, Some("me@box")));
        std::thread::scope(|scope| {
            for number in 0..8 {
                scope.spawn(move || add(&format!("box{number}")).expect("added"));
            }
        });
        assert_eq!(load(&saved).expect("saved").len(), 8);

        // One that does not know the lock saves in between.
        let once = std::cell::Cell::new(true);
        ssh()
            .change(&saved, |computers| {
                if once.take() {
                    std::fs::write(&saved, r#"[{"name":"other","address":"x"}]"#).expect("saved");
                }
                computers.retain(|computer| computer.name != "box0");
                Ok(())
            })
            .expect("saved");
        let names: Vec<_> = load(&saved).expect("saved");
        assert_eq!(names[0].name, "other");
    }

    #[test]
    fn a_missing_command_explains_itself() {
        let missing = Ssh {
            program: "/nonexistent/ssh".into(),
            saving: Mutex::default(),
        };
        assert!(missing.describe().problem.expect("problem").contains("ssh"));
        let (ssh, _directory, _saved) = fake();
        assert_eq!(ssh.describe().problem, None);
    }
}
