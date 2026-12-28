//! Keeping a command running on this computer: with systemd on Linux and launchd on macOS.
use crate::record::{absent, private};
use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

/// How long to wait before a command that ended is started again.
const AGAIN_SECONDS: u32 = 5;
/// How long a command may take to end when it is asked to.
pub const END_LIMIT: Duration = Duration::from_secs(60);

/// What the command needs to find the user's programs, settings and state again.
const VARIABLES: [&str; 11] = [
    "PATH",
    "SSH_AUTH_SOCK",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "BCODE_CONFIG",
    "BCODE_STATE_DIR",
    "BCODE_AUTH_VAULT",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NIX_SSL_CERT_FILE",
];

/// A command that is kept running.
#[derive(Clone, Debug)]
pub struct Service {
    /// Its name at the service manager.
    pub name: String,
    /// What it is, for the user.
    pub about: String,
    pub program: PathBuf,
    pub arguments: Vec<String>,
    /// Where it writes what goes wrong, where the service manager keeps no log itself.
    pub log: PathBuf,
}

/// Who keeps commands running here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Manager {
    /// The user's own, or that of the system for its administrator.
    #[cfg_attr(
        not(target_os = "linux"),
        allow(
            dead_code,
            reason = "only Linux has it, and its text is tested everywhere"
        )
    )]
    Systemd { of_user: bool },
    #[cfg_attr(
        not(target_os = "macos"),
        allow(
            dead_code,
            reason = "only macOS has it, and its text is tested everywhere"
        )
    )]
    Launchd,
}

/// How a service is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    Missing,
    Running,
    Stopped,
}

fn quoted(word: &str) -> String {
    // In a unit, `%` begins a specifier and `$` a variable.
    let word = word
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    format!("\"{word}\"")
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Run a program of the service manager. Returns what it printed, or what it complained about.
fn run(program: &str, arguments: &[&str]) -> Result<String, String> {
    let mut command = Command::new(program);
    command.args(arguments).stdin(Stdio::null());
    // A command over SSH may not have it, and then the user's manager is not found.
    #[cfg(target_os = "linux")]
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        let user = rustix::process::getuid().as_raw();
        command.env("XDG_RUNTIME_DIR", format!("/run/user/{user}"));
    }
    let output = command
        .output()
        .map_err(|error| format!("could not run {program}: {error}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let words = String::from_utf8_lossy(&output.stderr);
    let words = words.lines().rev().find(|line| !line.trim().is_empty());
    Err(format!(
        "{program} {}: {}",
        arguments.join(" "),
        words.map_or("it failed", str::trim)
    ))
}

impl Manager {
    /// The one of this computer.
    ///
    /// # Errors
    /// There is none, with the reason.
    #[cfg_attr(
        not(target_os = "linux"),
        allow(
            clippy::missing_const_for_fn,
            clippy::unnecessary_wraps,
            reason = "only Linux has to ask for it"
        )
    )]
    pub fn here() -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        return Ok(Self::Launchd);
        #[cfg(target_os = "linux")]
        {
            let of_user = !rustix::process::getuid().is_root();
            let manager = Self::Systemd { of_user };
            // It also fails for a manager that is degraded, which works.
            manager
                .control(&["show", "--property=Version"])
                .map(|_| manager)
                .map_err(|error| {
                    format!(
                        "nothing here would keep the broker running: it needs systemd, for your \
                         user if you are not the administrator ({error})"
                    )
                })
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        Err("a broker runs on Linux and macOS. `bcode broker places` shows where else".to_owned())
    }

    fn control(self, arguments: &[&str]) -> Result<String, String> {
        match self {
            Self::Systemd { of_user } => {
                let whose: &[&str] = if of_user { &["--user"] } else { &[] };
                run("systemctl", &[whose, arguments].concat())
            }
            Self::Launchd => run("launchctl", arguments),
        }
    }

    fn file(self, name: &str) -> Result<PathBuf, String> {
        let home = || std::env::home_dir().ok_or("the home directory is unknown");
        Ok(match self {
            Self::Systemd { of_user: false } => {
                PathBuf::from("/etc/systemd/system").join(format!("{name}.service"))
            }
            Self::Systemd { of_user: true } => std::env::var_os("XDG_CONFIG_HOME")
                .filter(|path| !path.is_empty())
                .map_or_else(
                    || home().map(|home| home.join(".config")),
                    |path| Ok(path.into()),
                )?
                .join("systemd/user")
                .join(format!("{name}.service")),
            Self::Launchd => home()?
                .join("Library/LaunchAgents")
                .join(format!("{name}.plist")),
        })
    }

    fn text(self, service: &Service) -> Result<String, String> {
        let program = service.program.to_str().ok_or("unsupported path")?;
        let words: Vec<_> = std::iter::once(program)
            .chain(service.arguments.iter().map(String::as_str))
            .collect();
        if words.iter().any(|word| word.contains(char::is_control)) {
            return Err("unsupported path".to_owned());
        }
        let variables = VARIABLES.iter().filter_map(|name| {
            let value = std::env::var(name).ok()?;
            (!value.is_empty() && !value.contains(char::is_control)).then_some((*name, value))
        });
        Ok(match self {
            Self::Systemd { of_user } => systemd(service, &words, variables, of_user),
            Self::Launchd => launchd(service, &words, variables),
        })
    }

    /// Start a service, or start it again when it is there, and from now on whenever it ends and
    /// with the computer. Returns what the user should know about that.
    pub fn install(self, service: &Service) -> Result<Option<String>, String> {
        let file = self.file(&service.name)?;
        let text = self.text(service)?;
        std::fs::create_dir_all(file.parent().ok_or("the service file has no directory")?)
            .and_then(|()| std::fs::write(&file, text))
            .map_err(|error| format!("could not write {}: {error}", file.display()))?;
        match self {
            Self::Systemd { of_user } => {
                let unit = format!("{}.service", service.name);
                self.control(&["daemon-reload"])?;
                self.control(&["enable", &unit])?;
                self.control(&["restart", &unit])?;
                if !of_user {
                    return Ok(None);
                }
                // Without it, everything of the user ends with their last session.
                Ok(run("loginctl", &["enable-linger"]).err().map(|_| {
                    "it ends when you log out there. `sudo loginctl enable-linger $USER` changes \
                     that"
                        .to_owned()
                }))
            }
            Self::Launchd => {
                if let Some(directory) = service.log.parent() {
                    private(directory)?;
                }
                let path = file.to_str().ok_or("unsupported path")?;
                self.boot_out(&service.name);
                // Over SSH, without somebody at the screen, only the second domain is there.
                let mut refused = String::new();
                for domain in Self::domains() {
                    // The old one may still be ending.
                    for _ in 0..20 {
                        match self.control(&["bootstrap", &domain, path]) {
                            Ok(_) => {
                                return Ok(Some(
                                    "it starts when you log in, not before".to_owned(),
                                ));
                            }
                            Err(error) => refused = error,
                        }
                        if !self.is_known(&domain, &service.name) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                }
                Err(refused)
            }
        }
    }

    fn domains() -> [String; 2] {
        #[cfg(unix)]
        let user = rustix::process::getuid().as_raw();
        #[cfg(not(unix))]
        let user = 0;
        [format!("gui/{user}"), format!("user/{user}")]
    }

    fn is_known(self, domain: &str, name: &str) -> bool {
        self.control(&["print", &format!("{domain}/{name}")])
            .is_ok()
    }

    fn boot_out(self, name: &str) {
        for domain in Self::domains() {
            let _ = self.control(&["bootout", &format!("{domain}/{name}")]);
        }
    }

    pub fn state(self, name: &str) -> Result<State, String> {
        if !self.file(name)?.exists() {
            return Ok(State::Missing);
        }
        let running = match self {
            Self::Systemd { .. } => {
                let unit = format!("{name}.service");
                self.control(&["show", "--property=ActiveState", &unit])?
                    .trim()
                    == "ActiveState=active"
            }
            Self::Launchd => Self::domains().iter().any(|domain| {
                self.control(&["print", &format!("{domain}/{name}")])
                    .is_ok_and(|told| told.lines().any(|line| line.trim() == "state = running"))
            }),
        };
        Ok(if running {
            State::Running
        } else {
            State::Stopped
        })
    }

    /// End a service until it is installed again. It succeeds when there is none.
    pub fn stop(self, name: &str) -> Result<(), String> {
        if self.state(name)? == State::Missing {
            return Ok(());
        }
        match self {
            Self::Systemd { .. } => self
                .control(&["disable", "--now", &format!("{name}.service")])
                .map(drop),
            Self::Launchd => {
                self.boot_out(name);
                // It is only asked to end.
                let deadline = std::time::Instant::now() + END_LIMIT;
                while self.state(name)? == State::Running {
                    if std::time::Instant::now() > deadline {
                        return Err(format!("{name} does not end"));
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
                Ok(())
            }
        }
    }

    /// The same, and forget it.
    pub fn remove(self, name: &str) -> Result<(), String> {
        self.stop(name)?;
        let file = self.file(name)?;
        absent(std::fs::remove_file(&file))
            .map_err(|error| format!("could not delete {}: {error}", file.display()))?;
        if matches!(self, Self::Systemd { .. }) {
            self.control(&["daemon-reload"])?;
        }
        Ok(())
    }

    /// The latest lines that it wrote.
    pub fn log(self, name: &str, file: &Path) -> Result<String, String> {
        match self {
            Self::Systemd { of_user } => {
                let unit = format!("--unit={name}.service");
                let whose: &[&str] = if of_user { &["--user"] } else { &[] };
                let rest = [&*unit, "--lines=100", "--no-pager", "--output=short-iso"];
                run("journalctl", &[whose, &rest].concat())
            }
            Self::Launchd => {
                let text = std::fs::read(file).unwrap_or_default();
                let text = String::from_utf8_lossy(&text);
                let lines: Vec<_> = text.lines().collect();
                Ok(lines[lines.len().saturating_sub(100)..].join("\n"))
            }
        }
    }
}

fn systemd(
    service: &Service,
    words: &[&str],
    variables: impl Iterator<Item = (&'static str, String)>,
    of_user: bool,
) -> String {
    let command = words.iter().map(|word| quoted(word)).collect::<Vec<_>>();
    let mut environment = String::new();
    for (name, value) in variables {
        // Here a `$` is only itself.
        let value = quoted(&value).replace("$$", "$");
        let _ = writeln!(environment, "Environment={name}={value}");
    }
    let wanted_by = if of_user {
        "default.target"
    } else {
        "multi-user.target"
    };
    format!(
        "[Unit]\n\
         Description={about}\n\
         # It is started again however often it ends.\n\
         StartLimitIntervalSec=0\n\
         \n\
         [Service]\n\
         ExecStart={command}\n\
         {environment}\
         Restart=always\n\
         RestartSec={AGAIN_SECONDS}\n\
         KillMode=mixed\n\
         TimeoutStopSec={limit}\n\
         UMask=0077\n\
         \n\
         [Install]\n\
         WantedBy={wanted_by}\n",
        about = service.about,
        command = command.join(" "),
        limit = END_LIMIT.as_secs(),
    )
}

fn launchd(
    service: &Service,
    words: &[&str],
    variables: impl Iterator<Item = (&'static str, String)>,
) -> String {
    let mut command = String::new();
    for word in words {
        let _ = writeln!(command, "    <string>{}</string>", xml(word));
    }
    let mut environment = String::new();
    for (name, value) in variables {
        // Each login has another one, and launchd gives it to what it starts.
        if name != "SSH_AUTH_SOCK" {
            let _ = writeln!(
                environment,
                "    <key>{name}</key><string>{}</string>",
                xml(&value)
            );
        }
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{name}</string>
  <key>ProgramArguments</key>
  <array>
{command}  </array>
  <key>EnvironmentVariables</key>
  <dict>
{environment}  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>{AGAIN_SECONDS}</integer>
  <key>ExitTimeOut</key><integer>{limit}</integer>
  <key>Umask</key><integer>63</integer>
  <key>StandardOutPath</key><string>/dev/null</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
        name = xml(&service.name),
        limit = END_LIMIT.as_secs(),
        log = xml(&service.log.display().to_string()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> Service {
        Service {
            name: "bcode-broker".to_owned(),
            about: "Bcode broker".to_owned(),
            program: "/opt/it's 100% \"b\"/bcode".into(),
            arguments: vec!["at".to_owned(), "$HOME & <x>".to_owned()],
            log: "/tmp/a&b.log".into(),
        }
    }

    #[test]
    fn a_unit_starts_exactly_the_command() {
        let service = service();
        let words = [&*service.program.to_string_lossy(), "at", "$HOME & <x>"];
        let variables = [("PATH", "/bin:/a b/$x%y".to_owned())];
        let unit = systemd(&service, &words, variables.into_iter(), true);
        assert!(
            unit.contains(r#"ExecStart="/opt/it's 100%% \"b\"/bcode" "at" "$$HOME & <x>""#),
            "{unit}"
        );
        assert!(
            unit.contains(r#"Environment=PATH="/bin:/a b/$x%%y""#),
            "{unit}"
        );
        assert!(unit.contains("Restart=always") && unit.contains("WantedBy=default.target"));
    }

    #[test]
    fn a_property_list_holds_the_words_as_text() {
        let service = service();
        let words = ["/bin/bcode", "$HOME & <x>"];
        let variables = [
            ("PATH", "/bin".to_owned()),
            ("SSH_AUTH_SOCK", "/tmp/agent".to_owned()),
        ];
        let list = launchd(&service, &words, variables.into_iter());
        assert!(
            list.contains("<string>$HOME &amp; &lt;x&gt;</string>"),
            "{list}"
        );
        assert!(list.contains("<string>/tmp/a&amp;b.log</string>"));
        assert!(list.contains("<key>KeepAlive</key><true/>"));
        assert!(!list.contains("SSH_AUTH_SOCK"));
    }
}
