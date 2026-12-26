//! What a machine gets from this computer: Bcode's configuration, who commits, and credentials.
//!
//! The machine keeps its credentials and notes of what it got in `~/.config/bcode/machine`, so that
//! sending again replaces them and nothing stays behind on a machine that should no longer have it.
use crate::{
    config::{self, CredentialConfig, MachinesConfig},
    github::{self, Github},
    providers::Provider,
    setup::{archive, home_paths, login, quote, remote},
};
use base64::Engine as _;
use bcode_machine_models::Machine;
use bcode_project_instructions::{DEFAULT_MAX_INSTRUCTION_BYTES, USER_INSTRUCTIONS_FILE_NAME};
use sha2::{Digest as _, Sha256};
use std::{
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::Command;
use toml::{Table, Value};

/// What Bcode reads from its configuration directory, besides `bcode.toml`. Sign-ins and devices
/// are also kept there and are not listed.
const CONFIGURATION: [&str; 6] = [
    USER_INSTRUCTIONS_FILE_NAME,
    "auth-pools.toml",
    "providers",
    "skills",
    "themes",
    "workflows",
];
const SETTINGS: &str = "bcode.toml";
/// Separates an answer from what a login shell prints first.
const MARK: &str = "--- machine ---";
const DIRECTORY: &str = "d=\"$HOME/.config/bcode/machine\"";
/// Links in a configuration directory could lead back into it.
const DEPTH: usize = 16;

/// Everything for one machine, read before the machine is touched.
#[derive(Debug, Default)]
pub struct Share {
    name: Option<String>,
    email: Option<String>,
    configuration: Option<Configuration>,
    pub github: Option<Github>,
    credentials: Vec<Credential>,
}

#[derive(Debug, Default)]
struct Configuration {
    settings: String,
    /// Files and directories beside the settings.
    entries: Vec<PathBuf>,
    /// What agents on machines are told, besides the user's own instructions.
    instructions: String,
}

struct Credential {
    name: String,
    config: CredentialConfig,
    /// Not read yet when only a command can tell.
    value: Option<Vec<u8>>,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.name)
    }
}

impl Share {
    /// Read what the settings name. Commands that print credentials may ask the user something, so
    /// they only run in `complete`. `instructions` are for this machine alone.
    pub async fn read(config: &MachinesConfig, instructions: &[String]) -> Result<Self, String> {
        let inherits = config.inherits();
        let author = config.git_author != Some(false);
        let must = config.git_author == Some(true);
        let mut share = Self {
            configuration: configuration(config, inherits, instructions)?,
            credentials: credentials(config)?,
            ..Self::default()
        };
        if author {
            for (part, own, value) in [
                ("name", &config.git.name, &mut share.name),
                ("email", &config.git.email, &mut share.email),
            ] {
                value.clone_from(own);
                if value.is_none() && inherits {
                    *value = author_here(part).await;
                    if value.is_none() && must {
                        return Err(format!("Git has no global user.{part} to copy"));
                    }
                }
            }
        }
        share.github = github::choose(config).await?;
        Ok(share)
    }

    /// Run the commands that print credentials.
    pub async fn complete(&mut self) -> Result<(), String> {
        for Credential {
            name,
            config,
            value,
        } in &mut self.credentials
        {
            let Some(command) = config.from.command.as_ref().filter(|_| value.is_none()) else {
                continue;
            };
            let output = Command::new("sh")
                .args(["-c", command])
                .stderr(Stdio::inherit())
                .output()
                .await
                .map_err(|error| error.to_string())?;
            if !output.status.success() || output.stdout.trim_ascii().is_empty() {
                return Err(format!("the command for the credential {name} gave none"));
            }
            *value = Some(output.stdout.trim_ascii_end().to_vec());
        }
        Ok(())
    }

    pub const fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.email.is_none()
            && self.configuration.is_none()
            && self.github.is_none()
            && self.credentials.is_empty()
    }

    /// Changes with anything that is sent, except the answers of commands, and with `more`.
    pub fn fingerprint(&self, more: &[u8]) -> Result<String, String> {
        let mut digest = Sha256::new();
        let mut add = |part: &[u8]| {
            digest.update(part.len().to_le_bytes());
            digest.update(part);
        };
        add(more);
        for part in [&self.name, &self.email] {
            add(part.as_deref().unwrap_or_default().as_bytes());
        }
        if let Some(configuration) = &self.configuration {
            add(configuration.settings.as_bytes());
            add(configuration.instructions.as_bytes());
            for entry in &configuration.entries {
                walk(entry, Path::new(""), DEPTH, &mut |path, file| {
                    add(path.to_string_lossy().as_bytes());
                    add(&fs::read(file)?);
                    Ok(())
                })
                .map_err(|error| format!("could not read {}: {error}", entry.display()))?;
            }
        }
        if let Some(github) = &self.github {
            add(github.token.as_bytes());
        }
        for credential in &self.credentials {
            add(credential.name.as_bytes());
            add(format!("{:?}", credential.config).as_bytes());
            if credential.config.from.command.is_none() {
                add(credential.value.as_deref().unwrap_or_default());
            }
        }
        let mut text = String::new();
        for byte in digest.finalize() {
            let _ = write!(text, "{byte:02x}");
        }
        Ok(text)
    }

    /// Give the machine all of this, in place of what it got before. When Bcode's settings were
    /// edited there, `replace` decides whether the edited file is set aside or kept in use, and
    /// then none of the configuration is sent. Returns whether everything was sent.
    pub async fn send(
        &self,
        provider: &Provider<'_>,
        machine: &Machine,
        replace: bool,
    ) -> Result<bool, String> {
        let settings = (self.configuration.as_ref())
            .is_some_and(|configuration| !configuration.settings.is_empty());
        let answer = remote(provider, machine, &login(&probe_command(settings)), &[]).await?;
        let (home, edited) = probed(&answer).ok_or("unexpected output from the machine")?;
        let held_back = edited && !replace;
        if held_back {
            eprintln!(
                "{}: Bcode's settings were changed there and stay; `bcode machine sync {}` \
                 replaces them",
                machine.name, machine.name
            );
        } else {
            let staged = tempfile::tempdir().map_err(|error| error.to_string())?;
            let names = self.stage(staged.path(), home)?;
            let packed = if names.is_empty() {
                Vec::new()
            } else {
                archive(staged.path(), &names).await?
            };
            let command = login(&configuration_command(&names));
            remote(provider, machine, &command, &packed).await?;
        }
        // On standard input, where no other user of the machine can see it.
        remote(
            provider,
            machine,
            &login("sh -s"),
            self.script()?.as_bytes(),
        )
        .await
        .map(|_| !held_back)
    }

    /// Lay the configuration out as the machine gets it, and name its parts.
    fn stage(&self, directory: &Path, home: &str) -> Result<Vec<&str>, String> {
        let Some(configuration) = &self.configuration else {
            return Ok(Vec::new());
        };
        let here = std::env::home_dir().ok_or("the home directory is unknown")?;
        let here = here.to_string_lossy();
        let moved = |text: &str| moved(text, &here, home);
        let failed = |error: std::io::Error| format!("could not copy the configuration: {error}");
        let mut names = Vec::new();
        if !configuration.settings.is_empty() {
            let settings = directory.join(SETTINGS);
            fs::write(settings, moved(&configuration.settings)).map_err(failed)?;
            names.push(SETTINGS);
        }
        for entry in &configuration.entries {
            let Some(name) = entry.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            walk(entry, Path::new(name), DEPTH, &mut |path, file| {
                let target = directory.join(path);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                if path
                    .extension()
                    .is_some_and(|extension| extension == "toml")
                {
                    fs::write(target, moved(&fs::read_to_string(file)?))
                } else {
                    fs::copy(file, target).map(drop)
                }
            })
            .map_err(failed)?;
            if directory.join(name).exists() {
                names.push(name);
            }
        }
        if !configuration.instructions.is_empty() {
            let file = directory.join(USER_INSTRUCTIONS_FILE_NAME);
            let own = if names.contains(&USER_INSTRUCTIONS_FILE_NAME) {
                fs::read_to_string(&file).map_err(failed)?
            } else {
                names.push(USER_INSTRUCTIONS_FILE_NAME);
                String::new()
            };
            let text = joined([own.as_str(), configuration.instructions.as_str()]);
            fs::write(file, text).map_err(failed)?;
        }
        Ok(names)
    }

    /// The commands that put credentials and Git's settings in place of the earlier ones.
    fn script(&self) -> Result<String, String> {
        let mut script = format!("{DIRECTORY}\n{REMOVE}");
        let mut git = String::new();
        let mut environment = false;
        if self.name.is_some() || self.email.is_some() {
            git.push_str("[user]\n");
            for (key, value) in [("name", &self.name), ("email", &self.email)] {
                if let Some(value) = value {
                    let _ = writeln!(git, "\t{key} = {}", git_value(value)?);
                }
            }
        }
        if let Some(Github { token, login }) = &self.github {
            put(&mut script, "github", token.as_bytes());
            git_host(&mut git, "github.com", "github", "x-access-token");
            // So that addresses for SSH, which has no key there, work too.
            git.push_str(
                "[url \"https://github.com/\"]\n\tinsteadOf = git@github.com:\n\t\
                 insteadOf = ssh://git@github.com/\n",
            );
            script.push_str(&gh_command(token, login.as_deref()));
        }
        for Credential {
            name,
            config,
            value,
        } in &self.credentials
        {
            let value = value
                .as_deref()
                .ok_or_else(|| format!("the credential {name} was not read"))?;
            put(&mut script, name, value);
            if let Some(variable) = &config.to.env {
                environment = true;
                let _ = writeln!(
                    script,
                    "echo 'export {variable}=\"$(cat \"$HOME/.config/bcode/machine/credentials/{name}\")\"' >>\"$d/environment\"\n\
                     echo 'set -gx {variable} (cat \"$HOME/.config/bcode/machine/credentials/{name}\" | string collect)' >>\"$d/environment.fish\""
                );
            }
            if let Some(file) = &config.to.file {
                for file in home_paths("credentials", std::slice::from_ref(file))? {
                    let file = quote(file);
                    let _ = writeln!(
                        script,
                        "f=\"$HOME\"/{file}\nmkdir -p \"${{f%/*}}\" && rm -f \"$f\" && cp \"$d/credentials/{name}\" \"$f\" && printf '%s\\n' {file} >>\"$d/files\""
                    );
                }
            }
            if let Some(host) = &config.to.git {
                let user = config.to.username.as_deref().unwrap_or("x-access-token");
                git_host(&mut git, host, name, user);
            }
        }
        if !git.is_empty() {
            let git = base64::engine::general_purpose::STANDARD.encode(git);
            let _ = write!(
                script,
                "printf %s '{git}' | base64 -d >\"$d/gitconfig\"\n{INCLUDE}"
            );
        }
        if environment {
            script.push_str(ENVIRONMENT);
        }
        Ok(script)
    }
}

/// Take away the credentials and Git settings the machine got, so that it can be copied. Bcode's
/// configuration and other copied files stay.
pub async fn remove(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    let script = Share::default().script()?;
    remote(provider, machine, &login("sh -s"), script.as_bytes())
        .await
        .map(drop)
}

/// Takes back the earlier credentials, wherever they went.
const REMOVE: &str = r#"set -e
umask 077
mkdir -p "$d"
hosts="${GH_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/gh}/hosts.yml"
if [ -e "$d/gh" ] && [ -s "$d/credentials/github" ] && grep -qF "$(cat "$d/credentials/github")" "$hosts" 2>/dev/null; then rm -f "$hosts"; fi
if [ -e "$d/files" ]; then while IFS= read -r file; do rm -f "$HOME/$file"; done <"$d/files"; fi
rm -rf "$d/gh" "$d/files" "$d/credentials" "$d/gitconfig" "$d/environment" "$d/environment.fish"
mkdir "$d/credentials"
"#;

/// Git reads a missing file as an empty one, so this line can stay.
const INCLUDE: &str = r#"cat >"$d/git-credential" <<'END'
# Answers Git with the credential $1 and the user name $2.
[ "$3" = get ] || exit 0
printf 'username=%s\npassword=%s\n' "$2" "$(cat "${0%/*}/credentials/$1")"
END
grep -qF 'bcode/machine/gitconfig' "$HOME/.gitconfig" 2>/dev/null || printf '[include]\n\tpath = ~/.config/bcode/machine/gitconfig\n' >>"$HOME/.gitconfig"
"#;

/// Login shells read these, and with them what an agent starts.
const ENVIRONMENT: &str = r#"line='[ ! -r "$HOME/.config/bcode/machine/environment" ] || . "$HOME/.config/bcode/machine/environment"'
for f in .profile .bash_profile .bash_login .zshenv; do
  case "$f" in .profile) ;; .zshenv) [ -e "$HOME/$f" ] || command -v zsh >/dev/null || continue ;; *) [ -e "$HOME/$f" ] || continue ;; esac
  grep -qF 'bcode/machine/environment' "$HOME/$f" 2>/dev/null || printf '\n%s\n' "$line" >>"$HOME/$f"
done
if command -v fish >/dev/null; then
  mkdir -p "$HOME/.config/fish/conf.d"
  echo 'test -r "$HOME/.config/bcode/machine/environment.fish"; and source "$HOME/.config/bcode/machine/environment.fish"' >"$HOME/.config/fish/conf.d/bcode-machine.fish"
fi
"#;

fn put(script: &mut String, name: &str, value: &[u8]) {
    let value = base64::engine::general_purpose::STANDARD.encode(value);
    let _ = writeln!(
        script,
        "printf %s '{value}' | base64 -d >\"$d/credentials/{name}\""
    );
}

/// Sign `gh` in, unless someone signed it in there.
fn gh_command(token: &str, login: Option<&str>) -> String {
    let mut hosts = String::from("github.com:\n");
    if let Some(login) = login {
        let _ = write!(
            hosts,
            "    users:\n        {login}:\n            oauth_token: {token}\n    user: {login}\n"
        );
    }
    let _ = write!(hosts, "    git_protocol: https\n    oauth_token: {token}\n");
    let hosts = base64::engine::general_purpose::STANDARD.encode(hosts);
    format!(
        "if [ ! -s \"$hosts\" ]; then mkdir -p \"${{hosts%/*}}\" && printf %s '{hosts}' | base64 -d >\"$hosts\" && : >\"$d/gh\"; fi\n"
    )
}

fn git_host(git: &mut String, host: &str, credential: &str, user: &str) {
    // The empty entry drops general helpers, which could answer with something else.
    let _ = write!(
        git,
        "[credential \"https://{host}\"]\n\thelper =\n\thelper = \"!sh \\\"$HOME/.config/bcode/machine/git-credential\\\" {credential} {user}\"\n"
    );
}

/// A value in Git's settings file.
fn git_value(value: &str) -> Result<String, String> {
    if value.contains(char::is_control) {
        return Err("Git's name and email are one line each".to_owned());
    }
    Ok(format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

async fn author_here(part: &str) -> Option<String> {
    let output = Command::new("git")
        .args(["config", "--global", "--includes", "--get"])
        .arg(format!("user.{part}"))
        .stdin(Stdio::null())
        .output()
        .await
        .ok()?;
    let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!value.is_empty()).then_some(value)
}

/// Texts as one, with an empty line between them.
fn joined<'a>(texts: impl IntoIterator<Item = &'a str>) -> String {
    let texts: Vec<_> = texts
        .into_iter()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect();
    let mut all = texts.join("\n\n");
    if !all.is_empty() {
        all.push('\n');
    }
    all
}

/// What agents on the machine are told: the files that the settings name, then what was given for
/// this machine alone. `own` is the user's own instructions, which go before it.
fn instructions(
    config: &MachinesConfig,
    more: &[String],
    own: Option<&PathBuf>,
) -> Result<String, String> {
    let mut texts = Vec::new();
    for path in &config.instructions {
        texts.push(read_text(&config::local_path(path)?)?);
    }
    texts.extend_from_slice(more);
    let text = joined(texts.iter().map(String::as_str));
    if text.is_empty() {
        return Ok(text);
    }
    let own = own.map_or_else(|| Ok(String::new()), |own| read_text(own))?;
    // Bcode reads no larger file, so agents would be told nothing at all.
    let size = joined([own.as_str(), text.as_str()]).len();
    if u64::try_from(size).is_ok_and(|size| size > DEFAULT_MAX_INSTRUCTION_BYTES) {
        return Err(format!(
            "the instructions for agents on the machine are larger than \
             {DEFAULT_MAX_INSTRUCTION_BYTES} bytes"
        ));
    }
    Ok(text)
}

/// A text file here, or why it cannot be used.
pub fn read_text(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|error| format!("could not read {}: {error}", path.display()))
}

/// The user's settings with the machine's own files merged over them, and what is beside them.
fn configuration(
    config: &MachinesConfig,
    inherits: bool,
    more: &[String],
) -> Result<Option<Configuration>, String> {
    let mut settings = Value::Table(Table::new());
    let mut entries = Vec::new();
    if inherits {
        settings = bcode_config_layers::load_raw_layers::<bcode_config_layers::LayersError>(
            &config::user_files(),
            &config::overrides(),
            |_, _| Ok(()),
        )
        .map_err(|error| error.to_string())?
        .value;
        let directory = bcode_config::default_config_dir();
        entries.extend(
            CONFIGURATION
                .iter()
                .map(|name| directory.join(name))
                .filter(|path| path.exists()),
        );
    }
    for path in &config.config {
        let path = config::local_path(path)?;
        let text = read_text(&path)?;
        let layer: Table = text
            .parse()
            .map_err(|error| format!("{}: {error}", path.display()))?;
        bcode_config::merge_config_values(&mut settings, Value::Table(layer));
    }
    if let Value::Table(settings) = &mut settings {
        only_portable(settings);
    }
    let own = entries
        .iter()
        .find(|entry| entry.ends_with(USER_INSTRUCTIONS_FILE_NAME));
    let instructions = instructions(config, more, own)?;
    // An empty table is empty text.
    let settings = toml::to_string(&settings).map_err(|error| error.to_string())?;
    if settings.is_empty() && entries.is_empty() && instructions.is_empty() {
        return Ok(None);
    }
    Ok(Some(Configuration {
        settings,
        entries,
        instructions,
    }))
}

/// Leave out what is about this computer: its machines, its plugin builds and where it keeps state.
fn only_portable(settings: &mut Table) {
    settings.remove("state");
    if let Some(Value::Table(plugins)) = settings.get_mut("plugins") {
        plugins.remove("sources");
        if let Some(Value::Table(config)) = plugins.get_mut("config") {
            config.remove("bcode.machines");
        }
    }
}

fn credentials(config: &MachinesConfig) -> Result<Vec<Credential>, String> {
    let mut credentials = Vec::new();
    for (name, config) in &config.credentials {
        if !config.enabled {
            continue;
        }
        crate::cli::check_name(name)
            .map_err(|_| format!("{name} cannot be the name of a credential"))?;
        if name == "github" {
            return Err("GitHub has its own setting, `github`".to_owned());
        }
        check_target(name, config)?;
        let from = &config.from;
        let value = match (&from.command, &from.env, &from.file) {
            (Some(_), None, None) => None,
            (None, Some(variable), None) => Some(
                std::env::var(variable)
                    .ok()
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| format!("{variable}, for the credential {name}, is not set"))?
                    .into_bytes(),
            ),
            (None, None, Some(path)) => {
                let path = config::local_path(path)?;
                Some(fs::read(&path).map_err(|error| {
                    format!(
                        "could not read {} for the credential {name}: {error}",
                        path.display()
                    )
                })?)
            }
            _ => {
                return Err(format!(
                    "the credential {name} comes `from` one of `command`, `env` and `file`"
                ));
            }
        };
        credentials.push(Credential {
            name: name.clone(),
            config: config.clone(),
            value,
        });
    }
    Ok(credentials)
}

/// These become part of shell commands and settings files.
fn check_target(name: &str, config: &CredentialConfig) -> Result<(), String> {
    let plain = |text: &str, more: &str| {
        !text.is_empty()
            && !text.starts_with('-')
            && text
                .chars()
                .all(|letter| letter.is_ascii_alphanumeric() || more.contains(letter))
    };
    let to = &config.to;
    let variable = |text: &str| plain(text, "_") && !text.starts_with(|c: char| c.is_ascii_digit());
    if to.env.is_none() && to.file.is_none() && to.git.is_none() {
        return Err(format!(
            "the credential {name} goes `to` one or more of `env`, `file` and `git`"
        ));
    }
    if to.env.as_deref().is_some_and(|text| !variable(text))
        || to.git.as_deref().is_some_and(|text| !plain(text, "-.:"))
        || to
            .username
            .as_deref()
            .is_some_and(|text| !plain(text, "-._@"))
    {
        return Err(format!("the credential {name} has an unusable target"));
    }
    if let Some(file) = &to.file {
        home_paths("credentials", std::slice::from_ref(file))?;
    }
    Ok(())
}

/// Paths in this computer's home directory, as paths in the machine's.
fn moved(text: &str, here: &str, there: &str) -> String {
    if here.len() < 2 {
        return text.to_owned();
    }
    text.replace(&format!("{here}/"), &format!("{there}/"))
}

/// Visit the files of an entry, following links, with their paths below `name`.
fn walk(
    entry: &Path,
    name: &Path,
    depth: usize,
    visit: &mut impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    // A link to nothing has nothing to copy.
    let Ok(metadata) = fs::metadata(entry) else {
        return Ok(());
    };
    if metadata.is_file() {
        return visit(name, entry);
    }
    if !metadata.is_dir() || depth == 0 {
        return Ok(());
    }
    let mut children = fs::read_dir(entry)?.collect::<Result<Vec<_>, _>>()?;
    children.sort_by_key(fs::DirEntry::file_name);
    for child in children {
        walk(
            &child.path(),
            &name.join(child.file_name()),
            depth - 1,
            visit,
        )?;
    }
    Ok(())
}

/// `settings` tells that Bcode's settings are to be sent. Those of a computer that never got any
/// are of no concern otherwise.
fn probe_command(settings: bool) -> String {
    format!(
        r#"{DIRECTORY}
echo '{MARK}'; echo "$HOME"
f="$HOME/.config/bcode/bcode.toml"
if [ -e "$f" ] && {{ {settings} || [ -e "$d/config-sum" ]; }} && [ "$(cksum <"$f")" != "$(cat "$d/config-sum" 2>/dev/null)" ]; then echo edited; else echo; fi"#
    )
}

/// The machine's home directory, and whether its Bcode settings are not those it got.
fn probed(answer: &str) -> Option<(&str, bool)> {
    let (_, answer) = answer.rsplit_once(MARK)?;
    let mut lines = answer.trim_start_matches('\n').lines();
    let home = lines.next().filter(|home| home.starts_with('/'))?;
    Some((home.trim_end_matches('/'), lines.next() == Some("edited")))
}

/// Unpack the configuration from standard input in place of what it had before. Instructions that
/// are the machine's own stay in front of those sent, and are alone again once none are.
fn configuration_command(names: &[&str]) -> String {
    let list = names.join("\n");
    let paths = names.join(" ");
    let settings = names.contains(&SETTINGS);
    let mut unpack = String::new();
    if !names.is_empty() {
        let _ = writeln!(
            unpack,
            r#"printf '%s\n' '{list}' >"$d/config-files"
if {instructions} && [ -e AGENTS.md ]; then cat AGENTS.md >"$d/own.md"; mv AGENTS.md "$d/AGENTS.md"; fi
chmod -R u+w {paths} 2>/dev/null || :
tar -xf -
chmod -R u+w {paths}
if [ -e "$d/own.md" ]; then {{ echo; cat AGENTS.md; }} >>"$d/own.md"; mv "$d/own.md" AGENTS.md; fi"#,
            instructions = names.contains(&USER_INSTRUCTIONS_FILE_NAME)
        );
    }
    if settings {
        unpack.push_str("cksum <bcode.toml >\"$d/config-sum\"\n");
    }
    format!(
        r#"set -e
{DIRECTORY}
umask 077
mkdir -p "$d"
cd "$HOME/.config/bcode"
if [ -e bcode.toml ] && {{ {settings} || [ -e "$d/config-sum" ]; }} && [ "$(cksum <bcode.toml)" != "$(cat "$d/config-sum" 2>/dev/null)" ]; then mv bcode.toml bcode.toml.replaced; fi
if [ -e "$d/config-files" ]; then while IFS= read -r name; do chmod -R u+w "./$name" 2>/dev/null || :; rm -rf "./$name"; done <"$d/config-files"; fi
rm -f "$d/config-files" "$d/config-sum" "$d/own.md"
if [ -e "$d/AGENTS.md" ] || [ -L "$d/AGENTS.md" ]; then mv -f "$d/AGENTS.md" AGENTS.md; fi
{unpack}"#
    )
}

#[cfg(all(test, unix))]
#[path = "share_tests.rs"]
mod tests;
