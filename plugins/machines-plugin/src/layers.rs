//! Layers: the user's own scripts, each leaving something useful on a machine.
//!
//! What a layer does is its own business. This module orders the wanted ones and runs those the
//! machine does not have. A machine notes each finished layer on its disk, so a copy of it has
//! them too. Nothing here needs more from a provider than a way to run commands.
use crate::{
    config::{LayerConfig, MachinesConfig},
    providers::Provider,
    setup::{login, quote, remote},
};
use bcode_machine_models::Machine;
use sha2::{Digest as _, Sha256};
use std::{collections::BTreeSet, fmt::Write as _};

/// Ends the answer of a machine that already had the layer.
const PRESENT: &str = "--- layer present ---";

/// One layer, ready to run.
#[derive(Debug)]
pub struct Layer {
    pub name: String,
    script: Vec<u8>,
    /// Changes with the script and with every layer below it.
    key: String,
}

/// The named layers and everything they need, each once and after what it needs.
pub fn resolve(config: &MachinesConfig, names: &[String]) -> Result<Vec<Layer>, String> {
    let mut layers = Vec::new();
    for name in names {
        visit(config, name, &mut BTreeSet::new(), &mut layers)?;
    }
    Ok(layers)
}

fn visit<'a>(
    config: &'a MachinesConfig,
    name: &'a str,
    open: &mut BTreeSet<&'a str>,
    done: &mut Vec<Layer>,
) -> Result<(), String> {
    if done.iter().any(|layer| layer.name == name) {
        return Ok(());
    }
    let layer = config
        .layers
        .get(name)
        .ok_or_else(|| format!("no machine layer is called {name}"))?;
    crate::cli::check_name(name).map_err(|_| format!("{name} cannot be the name of a layer"))?;
    if !open.insert(name) {
        return Err(format!("the machine layer {name} needs itself"));
    }
    for needed in &layer.needs {
        visit(config, needed, open, done)?;
    }
    open.remove(name);
    let script = script(name, layer)?;
    let mut digest = Sha256::new();
    for needed in &layer.needs {
        if let Some(below) = done.iter().find(|layer| layer.name == *needed) {
            digest.update(&below.key);
        }
    }
    digest.update(&script);
    let mut key = String::new();
    for byte in digest.finalize() {
        let _ = write!(key, "{byte:02x}");
    }
    done.push(Layer {
        name: name.to_owned(),
        script,
        key,
    });
    Ok(())
}

fn script(name: &str, layer: &LayerConfig) -> Result<Vec<u8>, String> {
    match (&layer.run, &layer.script) {
        (Some(run), None) => Ok(run.clone().into_bytes()),
        (None, Some(path)) => {
            let path = match path.strip_prefix("~") {
                Ok(rest) => std::env::home_dir()
                    .ok_or("the home directory is unknown")?
                    .join(rest),
                Err(_) => path.clone(),
            };
            std::fs::read(&path)
                .map_err(|error| format!("could not read {}: {error}", path.display()))
        }
        _ => Err(format!(
            "the machine layer {name} takes either `run` or `script`"
        )),
    }
}

/// Run the layers the machine does not have yet, in order. What they print is shown.
pub async fn apply(
    provider: &Provider<'_>,
    machine: &Machine,
    layers: &[Layer],
) -> Result<(), String> {
    for Layer { name, script, key } in layers {
        eprintln!("{}: layer {name}", machine.name);
        let output = remote(provider, machine, &login(&command(name, key)), script)
            .await
            .map_err(|error| format!("the layer {name} did not finish: {error}"))?;
        if output.trim_end().ends_with(PRESENT) {
            eprintln!("{}: layer {name} is already there", machine.name);
        }
    }
    Ok(())
}

/// Run the script on standard input unless its key is noted, and note it once it succeeded.
fn command(name: &str, key: &str) -> String {
    format!(
        r#"notes="${{XDG_STATE_HOME:-$HOME/.local/state}}/bcode/machine-layers"
note="$notes"/{name}
if [ "$(cat "$note" 2>/dev/null)" = {key} ]; then echo '{PRESENT}'; exit 0; fi
mkdir -p "$notes" && rm -f "$note" && script=$(mktemp "$notes/.run.XXXXXX") || exit 1
trap 'rm -f "$script"' EXIT
cat >"$script" && chmod 700 "$script" && cd || exit 1
case "$(head -n 1 "$script")" in
'#!'*) "$script" </dev/null >&2 ;;
*) sh -e "$script" </dev/null >&2 ;;
esac || exit 1
echo {key} >"$note"
"#,
        name = quote(name),
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        io::Write as _,
        path::Path,
        process::{Command, Output, Stdio},
    };

    fn config(layers: &[(&str, &[&str], &str)]) -> MachinesConfig {
        MachinesConfig {
            layers: layers
                .iter()
                .map(|(name, needs, run)| {
                    let layer = LayerConfig {
                        needs: needs.iter().map(|&need| need.to_owned()).collect(),
                        run: Some((*run).to_owned()),
                        script: None,
                    };
                    ((*name).to_owned(), layer)
                })
                .collect(),
            ..MachinesConfig::default()
        }
    }

    fn resolved(config: &MachinesConfig, names: &[&str]) -> Result<Vec<Layer>, String> {
        let names: Vec<_> = names.iter().map(|&name| name.to_owned()).collect();
        resolve(config, &names)
    }

    #[test]
    fn layers_come_once_and_after_what_they_need() {
        let config = config(&[
            ("api", &["tools"], "api"),
            ("tools", &[], "tools"),
            ("web", &["tools", "api"], "web"),
        ]);
        let layers = resolved(&config, &["web", "api"]).expect("layers");
        let names: Vec<_> = layers.iter().map(|layer| &*layer.name).collect();
        assert_eq!(names, ["tools", "api", "web"]);
        assert!(resolved(&config, &[]).expect("none").is_empty());
    }

    #[test]
    fn mistakes_show_before_anything_runs() {
        let mut config = config(&[("a", &["b"], ""), ("b", &["a"], ""), ("../x", &[], "")]);
        config.layers.insert("empty".into(), LayerConfig::default());
        let unreadable = LayerConfig {
            script: Some("/does/not/exist".into()),
            ..LayerConfig::default()
        };
        config.layers.insert("unreadable".into(), unreadable);
        for name in ["a", "missing", "../x", "empty", "unreadable"] {
            assert!(resolved(&config, &[name]).is_err(), "{name}");
        }
    }

    #[test]
    fn a_change_below_a_layer_changes_it_too() {
        let key = |tools: &str| {
            let config = config(&[("tools", &[], tools), ("web", &["tools"], "web")]);
            let mut layers = resolved(&config, &["web"]).expect("layers");
            layers.pop().expect("web").key
        };
        assert_eq!(key("one"), key("one"));
        assert_ne!(key("one"), key("two"));
    }

    fn run(home: &Path, layer: &Layer) -> Output {
        let mut child = Command::new("sh")
            .args(["-c", &login(&command(&layer.name, &layer.key))])
            .env("HOME", home)
            .env("SHELL", "/bin/sh")
            .env_remove("XDG_STATE_HOME")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("shell");
        let mut input = child.stdin.take().expect("input");
        // One that is already there does not read its script.
        let _ = input.write_all(&layer.script);
        drop(input);
        child.wait_with_output().expect("output")
    }

    #[test]
    fn a_finished_layer_is_skipped_until_it_changes() {
        let home = tempfile::tempdir().expect("home");
        let runs = || std::fs::read_to_string(home.path().join("runs")).unwrap_or_default();
        let layer = |script: &str| {
            resolved(&config(&[("web", &[], script)]), &["web"])
                .expect("layers")
                .remove(0)
        };
        let one = layer("echo one >>runs; echo shown");
        let output = run(home.path(), &one);
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "");
        assert!(String::from_utf8_lossy(&output.stderr).contains("shown"));
        let output = run(home.path(), &one);
        assert!(String::from_utf8_lossy(&output.stdout).contains(PRESENT));
        assert_eq!(runs(), "one\n");

        // The script may choose its interpreter.
        let two = layer("#!/usr/bin/env bash\nwords=(two); echo \"${words[0]}\" >>runs");
        assert!(run(home.path(), &two).status.success());
        assert_eq!(runs(), "one\ntwo\n");

        // One that fails, at any line, is not noted, and neither is what it replaced.
        let broken = layer("echo broken >>runs\nfalse\necho not reached >>runs");
        assert!(!run(home.path(), &broken).status.success());
        assert!(!run(home.path(), &broken).status.success());
        assert!(run(home.path(), &two).status.success());
        assert_eq!(runs(), "one\ntwo\nbroken\nbroken\ntwo\n");
        let notes = home.path().join(".local/state/bcode/machine-layers");
        assert_eq!(std::fs::read_dir(notes).expect("notes").count(), 1);
    }
}
