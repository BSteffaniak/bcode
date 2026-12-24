//! Preparing a machine: Bcode, the user's files, its own broker identity, then the user's script.
use crate::{
    claude::{self, SignIn},
    config::{BrokerConfig, MachinesConfig},
    install,
    providers::Provider,
};
use bcode_machine_models::Machine;
use std::{
    fmt::Write as _,
    path::{Component, Path},
    process::Stdio,
};
use tokio::{io::AsyncWriteExt as _, process::Command};

/// The machine's broker identity, on the machine.
const IDENTITY: &str = "\"$HOME/.config/bcode/auth-broker-device.json\"";

/// Quote one word for a POSIX shell.
pub fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// The user's command line, in the machine's login shell.
pub fn login_shell(command: &str) -> String {
    format!("exec \"${{SHELL:-sh}}\" -lc {}", quote(command))
}

/// Where programs are usually installed. A login shell may leave these out for a command over SSH,
/// as fish does with nix-darwin.
const PROGRAMS: &str = "$HOME/.local/bin:$HOME/.nix-profile/bin:/etc/profiles/per-user/$(id -un)/bin:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/opt/homebrew/bin:/usr/local/bin";

/// A POSIX command line that sees the environment of the machine's login shell, whichever shell
/// that is, and finds a Bcode installed by this plugin or in a usual place.
pub fn login(command: &str) -> String {
    use base64::Engine as _;
    let command = format!("PATH=\"$PATH:{PROGRAMS}\"; export PATH; {command}");
    // Shells disagree on quoting, but not about letters and digits.
    let command = base64::engine::general_purpose::STANDARD.encode(command);
    login_shell(&format!(
        "exec sh -c 'eval \"$(echo {command} | base64 -d)\"'"
    ))
}

/// Run a shell command line on the machine and return what it prints.
pub async fn remote(
    provider: &Provider<'_>,
    machine: &Machine,
    command: &str,
    input: &[u8],
) -> Result<String, String> {
    let reach = provider.reach(&machine.id, false).await?;
    let mut child = Command::new(&reach.program)
        .args(&reach.args)
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("could not run {}: {error}", reach.program))?;
    if let Some(mut stdin) = child.stdin.take() {
        // A command that ends without reading its input reports its own failure.
        let _ = stdin.write_all(input).await;
    }
    let output = child
        .wait_with_output()
        .await
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!("a setup command failed on {}", machine.name));
    }
    String::from_utf8(output.stdout).map_err(|_| "unexpected output from the machine".to_owned())
}

/// Run this Bcode's own broker commands as the owner.
async fn broker(config: &MachinesConfig, arguments: &[&str]) -> Result<(), String> {
    let Some(broker) = &config.broker else {
        return Ok(());
    };
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let output = Command::new(program)
        .args(["auth-broker", "machines", "--device"])
        .arg(&broker.owner_device)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "auth broker: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

/// Prepare the machine as configured. Repeating it gives the machine a new identity and ends the
/// access of its earlier one, which is also how a copied machine gets its own. A computer the user
/// already had only gets Bcode and a sign-in chosen for it.
pub async fn prepare(
    provider: &Provider<'_>,
    machine: &Machine,
    config: &MachinesConfig,
    sign_in: Option<&SignIn>,
) -> Result<(), String> {
    // The broker is set up with it.
    install::ensure(provider, machine, config.bcode.as_deref()).await?;
    let own = provider.info.existing;
    // Before anything adds its own settings beside those in the files.
    if !own && !config.files.is_empty() {
        let files = home_paths(&config.files)?;
        let home = std::env::home_dir().ok_or("the home directory is unknown")?;
        let archive = archive(&home, &files).await?;
        remote(provider, machine, &login(&unpack_command(&files)), &archive).await?;
    }
    if !own && config.git_author {
        let command = author_command(&author("name").await?, &author("email").await?);
        remote(provider, machine, &login(&command), &[]).await?;
    }
    if let Some(sign_in) = sign_in {
        claude::apply(provider, machine, sign_in).await?;
    }
    if let Some(settings) = &config.broker
        && [&settings.claude, &settings.codex, &settings.github]
            .iter()
            .all(|credential| credential.is_none())
    {
        return Err("the broker settings name no credential to use".to_owned());
    }
    // The broker gives a machine only what the machine uses.
    let claude = config
        .broker
        .as_ref()
        .and_then(|settings| settings.claude.as_ref())
        .filter(|_| sign_in == Some(&SignIn::Broker));
    let mut credentials: Vec<_> = config
        .broker
        .iter()
        .flat_map(|settings| [claude, settings.codex.as_ref(), settings.github.as_ref()])
        .take(if own { 1 } else { 3 })
        .flatten()
        .collect();
    credentials.sort();
    credentials.dedup();
    if let Some(settings) = config.broker.as_ref().filter(|_| !credentials.is_empty()) {
        let output = remote(
            provider,
            machine,
            &login(&init_command(&settings.url, &machine.id)),
            &[],
        )
        .await?;
        // A login shell may print greetings first.
        let key = output.lines().next_back().unwrap_or_default();
        let mut arguments = vec!["add", &*machine.id, "--public-key", key];
        for credential in &credentials {
            arguments.extend(["--allow", credential.as_str()]);
        }
        let limit = settings.daily_tokens.map(|tokens| tokens.to_string());
        if let Some(limit) = &limit {
            arguments.extend(["--daily-tokens", limit]);
        }
        broker(config, &arguments).await?;
        let connect = connect_command(settings, claude, own);
        remote(provider, machine, &login(&connect), &[]).await?;
    }
    if let Some(script) = config.setup.as_ref().filter(|_| !own) {
        let script = std::fs::read(script)
            .map_err(|error| format!("could not read {}: {error}", script.display()))?;
        remote(provider, machine, &login("sh -s"), &script).await?;
    }
    Ok(())
}

/// End the machine's broker access. Without a broker there is none to end.
pub async fn disconnect(machine: &Machine, config: &MachinesConfig) -> Result<(), String> {
    match broker(config, &["remove", &machine.id]).await {
        // Never registered, or already removed.
        Err(error) if error.contains("broker_name_unknown") => Ok(()),
        result => result,
    }
}

/// Configured paths, which must stay inside the home directory.
fn home_paths(files: &[String]) -> Result<Vec<&str>, String> {
    files
        .iter()
        .map(|file| {
            let path = file.strip_prefix("~/").unwrap_or(file);
            let inside = Path::new(path)
                .components()
                .all(|part| matches!(part, Component::Normal(_)));
            if inside && !path.is_empty() && !path.starts_with('-') {
                Ok(path)
            } else {
                Err(format!(
                    "`files` takes paths in the home directory, not {file}"
                ))
            }
        })
        .collect()
}

/// Pack files with the contents of what they link to.
async fn archive(home: &Path, files: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("tar")
        .arg("-C")
        .arg(home)
        .args(["-chf", "-"])
        .args(files)
        // Without it macOS adds files that hold its own attributes.
        .env("COPYFILE_DISABLE", "1")
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| format!("could not run tar: {error}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(format!(
            "could not read the configured files: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// A configuration manager's files are read-only, which would stop the next copy and every edit.
fn unpack_command(files: &[&str]) -> String {
    let files: Vec<_> = files.iter().map(|file| quote(file)).collect();
    let writable = format!("chmod -R u+w {}", files.join(" "));
    format!("cd && {{ {writable} 2>/dev/null; tar -xf - && {writable}; }}")
}

async fn author(part: &str) -> Result<String, String> {
    let output = Command::new("git")
        .args(["config", "--global", "--includes", "--get"])
        .arg(format!("user.{part}"))
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| format!("could not run git: {error}"))?;
    let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if value.is_empty() {
        return Err(format!("Git has no global user.{part} to copy"));
    }
    Ok(value)
}

fn author_command(name: &str, email: &str) -> String {
    format!(
        "git config --global user.name {} && git config --global user.email {}",
        quote(name),
        quote(email)
    )
}

fn init_command(url: &str, name: &str) -> String {
    format!(
        "umask 077 && mkdir -p \"$HOME/.config/bcode\" && rm -f {IDENTITY} && \
         bcode auth-broker init --device {IDENTITY} --broker-url {} --name {}",
        quote(url),
        quote(name)
    )
}

fn connect_command(settings: &BrokerConfig, claude: Option<&String>, own: bool) -> String {
    let mut command = format!("bcode auth-broker connect --device {IDENTITY}");
    for (option, credential) in [
        ("--claude", claude),
        ("--codex", settings.codex.as_ref().filter(|_| !own)),
        ("--github", settings.github.as_ref().filter(|_| !own)),
    ] {
        if let Some(credential) = credential {
            let _ = write!(command, " {option} {}", quote(credential));
        }
    }
    command
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn shell(command: &str) -> String {
        let output = std::process::Command::new("sh")
            .args(["-c", command])
            .env("SHELL", "/bin/sh")
            .output()
            .expect("shell");
        String::from_utf8(output.stdout).expect("text")
    }

    #[test]
    fn words_reach_the_machine_unchanged() {
        for word in ["plain", "it's", "$HOME `id`; exit", "a\nb", ""] {
            assert_eq!(shell(&format!("printf %s {}", quote(word))), word);
            let nested = login(&format!("printf %s {}", quote(word)));
            assert_eq!(shell(&nested), word);
        }
    }

    #[test]
    fn copied_files_stay_in_the_home_directory() {
        let paths = |file: &str| home_paths(&[file.to_owned()]).map(|paths| paths.join(","));
        assert_eq!(
            paths("~/.claude/CLAUDE.md").as_deref(),
            Ok(".claude/CLAUDE.md")
        );
        assert_eq!(paths(".config/bcode").as_deref(), Ok(".config/bcode"));
        for file in ["", "~/", "/etc/passwd", "../x", "a/../../x", "-T"] {
            assert!(paths(file).is_err(), "{file}");
        }
    }

    #[tokio::test]
    async fn files_are_copied_again_even_when_they_are_read_only_links() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let directory = tempfile::tempdir().expect("directory");
        let (here, there) = (
            directory.path().join("here"),
            directory.path().join("there"),
        );
        std::fs::create_dir_all(here.join("it's")).expect("here");
        std::fs::create_dir(&there).expect("there");
        let managed = directory.path().join("managed");
        symlink(&managed, here.join("it's/config")).expect("link");
        let files = ["it's"];
        for contents in ["one", "two"] {
            let _ = std::fs::remove_file(&managed);
            std::fs::write(&managed, contents).expect("write");
            let read_only = std::fs::Permissions::from_mode(0o444);
            std::fs::set_permissions(&managed, read_only).expect("mode");
            let packed = archive(&here, &files).await.expect("archive");
            let mut unpacking = Command::new("sh")
                .args(["-c", &unpack_command(&files)])
                .env("HOME", &there)
                .stdin(Stdio::piped())
                .spawn()
                .expect("shell");
            let mut input = unpacking.stdin.take().expect("input");
            input.write_all(&packed).await.expect("send");
            drop(input);
            assert!(unpacking.wait().await.expect("wait").success());
            let copy = there.join("it's/config");
            assert_eq!(std::fs::read_to_string(&copy).expect("copy"), contents);
            let mode = std::fs::symlink_metadata(&copy).expect("metadata");
            assert!(mode.is_file() && !mode.permissions().readonly());
        }
        assert!(archive(&here, &["missing"]).await.is_err());
    }

    #[test]
    fn connecting_names_only_the_configured_tools() {
        let mut settings = BrokerConfig {
            url: String::new(),
            owner_device: "owner.json".into(),
            claude: Some("plan".into()),
            codex: None,
            github: None,
            daily_tokens: None,
        };
        let claude = settings.claude.clone();
        assert!(
            connect_command(&settings, claude.as_ref(), false).ends_with(".json\" --claude 'plan'")
        );
        settings.codex = Some("chat gpt".into());
        settings.github = Some("git".into());
        assert!(
            connect_command(&settings, None, false)
                .ends_with(".json\" --codex 'chat gpt' --github 'git'")
        );
        assert!(connect_command(&settings, None, true).ends_with(".json\""));
    }
}
