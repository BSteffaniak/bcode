//! Preparing a machine: its own broker identity, then the user's script.
use crate::{
    config::{BrokerConfig, MachinesConfig},
    providers::Provider,
};
use bcode_machine_models::Machine;
use std::{fmt::Write as _, process::Stdio};
use tokio::{io::AsyncWriteExt as _, process::Command};

/// The machine's broker identity, on the machine.
const IDENTITY: &str = "\"$HOME/.config/bcode/auth-broker-device.json\"";

/// Quote one word for a POSIX shell.
pub fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// A command line that sees the machine's login environment, where tools are on `PATH`.
pub fn login(command: &str) -> String {
    format!("exec \"${{SHELL:-sh}}\" -lc {}", quote(command))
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
/// access of its earlier one, which is also how a copied machine gets its own.
pub async fn prepare(
    provider: &Provider<'_>,
    machine: &Machine,
    config: &MachinesConfig,
) -> Result<(), String> {
    if let Some(settings) = &config.broker {
        let mut credentials: Vec<_> = [&settings.claude, &settings.codex, &settings.github]
            .into_iter()
            .flatten()
            .collect();
        credentials.sort();
        credentials.dedup();
        if credentials.is_empty() {
            return Err("the broker settings name no credential to use".to_owned());
        }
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
        let connect = connect_command(settings);
        remote(provider, machine, &login(&connect), &[]).await?;
    }
    if let Some(script) = &config.setup {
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

fn init_command(url: &str, name: &str) -> String {
    format!(
        "umask 077 && mkdir -p \"$HOME/.config/bcode\" && rm -f {IDENTITY} && \
         bcode auth-broker init --device {IDENTITY} --broker-url {} --name {}",
        quote(url),
        quote(name)
    )
}

fn connect_command(settings: &BrokerConfig) -> String {
    let mut command = format!("bcode auth-broker connect --device {IDENTITY}");
    for (option, credential) in [
        ("--claude", &settings.claude),
        ("--codex", &settings.codex),
        ("--github", &settings.github),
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
    fn connecting_names_only_the_configured_tools() {
        let mut settings = BrokerConfig {
            url: String::new(),
            owner_device: "owner.json".into(),
            claude: Some("plan".into()),
            codex: None,
            github: None,
            daily_tokens: None,
        };
        assert!(connect_command(&settings).ends_with(".json\" --claude 'plan'"));
        settings.claude = None;
        settings.codex = Some("chat gpt".into());
        settings.github = Some("git".into());
        assert!(connect_command(&settings).ends_with(".json\" --codex 'chat gpt' --github 'git'"));
    }
}
