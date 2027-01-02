//! What a machine gets from this computer: Bcode's configuration, who commits, and credentials.
//!
//! The machine keeps its credentials and notes of what it got in `~/.config/bcode/machine`, so that
//! sending again replaces them and nothing stays behind on a machine that should no longer have it.
use crate::{
    cli::printable,
    config::{self, CredentialConfig, MachinesConfig},
    ending::Agreed,
    github::{self, Github},
    providers::Provider,
    put::Put,
    setup::{archive, home_paths, login, quote, remote},
    sign_ins::older::Copies,
    written,
};
use base64::Engine as _;
use bcode_config::ConfigLoadOverrides;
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

/// What was changed on a machine since it got it, or was there before, by its path there. Sending
/// everything again would replace it or take it away.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Changed {
    /// Of Bcode's configuration.
    configuration: Vec<String>,
    /// Settings there that would go away, where nobody noted that they were given to that machine.
    settings: Vec<String>,
    /// Files that credentials are put in.
    credentials: Vec<String>,
    /// Of the files that the setting `files` names.
    files: Vec<String>,
}

impl Changed {
    /// Leave out what the user agreed to lose.
    fn without(mut self, agreed: &Agreed) -> Self {
        for paths in [
            &mut self.configuration,
            &mut self.settings,
            &mut self.credentials,
            &mut self.files,
        ] {
            paths.retain(|path| !agreed.has(path));
        }
        self
    }

    /// All of it.
    pub fn all(self) -> Vec<String> {
        [
            self.configuration,
            self.settings,
            self.credentials,
            self.files,
        ]
        .concat()
    }
}

/// The configuration as one machine gets it.
struct Staged<'a> {
    directory: tempfile::TempDir,
    names: Vec<&'a str>,
}

/// Everything for one machine, read before the machine is touched.
#[derive(Debug, Default)]
pub struct Share {
    name: Option<String>,
    email: Option<String>,
    configuration: Option<Configuration>,
    pub github: Option<Github>,
    /// Whether that is a copy which the user did not name.
    pub is_copy: bool,
    /// What there is to say about the sign-in to GitHub.
    pub note: Option<String>,
    /// The machine may have settings that it was created with and that are not in here.
    pub may_drop_settings: bool,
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
    /// they only run in `complete`. `instructions` and `layers`, which are settings of Bcode as TOML,
    /// are for this machine alone.
    pub async fn read(
        config: &MachinesConfig,
        instructions: &[String],
        layers: &[&str],
        copies: Copies,
    ) -> Result<Self, String> {
        let inherits = config.inherits();
        let author = config.git_author != Some(false);
        let must = config.git_author == Some(true);
        let mut share = Self {
            configuration: configuration(config, instructions, layers)?,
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
        let chosen = github::choose(config, copies).await?;
        (share.github, share.note) = (chosen.github, chosen.note);
        share.is_copy = chosen.is_copy;
        Ok(share)
    }

    /// The settings of Bcode that go along and look like they hold a key, by their names.
    pub fn written_keys(&self) -> Result<Vec<String>, String> {
        let Some(configuration) = &self.configuration else {
            return Ok(Vec::new());
        };
        let mut names = written::keys(&configuration.settings);
        for entry in &configuration.entries {
            let name = Path::new(entry.file_name().unwrap_or_default());
            walk(entry, name, DEPTH, &mut |name, file| {
                if file.extension().is_some_and(|kind| kind == "toml") {
                    // One that is no text holds no setting either.
                    let text = String::from_utf8(fs::read(file)?).unwrap_or_default();
                    let keys = written::keys(&text).into_iter();
                    names.extend(keys.map(|key| format!("{key} in {}", name.display())));
                }
                Ok(())
            })
            .map_err(|error| format!("could not read {}: {error}", entry.display()))?;
        }
        Ok(names)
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

    /// Lay the configuration out for this machine, which tells where its home directory is.
    async fn staged(
        &self,
        provider: &Provider<'_>,
        machine: &Machine,
    ) -> Result<Staged<'_>, String> {
        let command = login(&format!("echo '{MARK}'; echo \"$HOME\""));
        let answer = remote(provider, machine, &command, &[]).await?;
        let home = home_there(&answer).ok_or("unexpected output from the machine")?;
        let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
        let names = self.stage(directory.path(), home)?;
        Ok(Staged { directory, names })
    }

    /// What was changed there, and sending this would replace or take away. `files` are those of the
    /// setting with that name, when they are sent too. This changes nothing there.
    pub async fn changed(
        &self,
        provider: &Provider<'_>,
        machine: &Machine,
        files: &[&str],
    ) -> Result<Changed, String> {
        let staged = self.staged(provider, machine).await?;
        self.changed_from(provider, machine, &staged, files).await
    }

    async fn changed_from(
        &self,
        provider: &Provider<'_>,
        machine: &Machine,
        staged: &Staged<'_>,
        files: &[&str],
    ) -> Result<Changed, String> {
        let mut wanted = sums("c", staged.directory.path(), &staged.names)?;
        wanted.push_str(&self.credential_sums()?);
        if !files.is_empty() {
            let home = std::env::home_dir().ok_or("the home directory is unknown")?;
            wanted.push_str(&sums("h", &home, files)?);
        }
        let answer = remote(provider, machine, &login(CHANGED), wanted.as_bytes()).await?;
        let changed = changed_there(&answer);
        let mut changed = changed.ok_or("unexpected output from the machine")?;
        // One that was edited there is told as a whole.
        let edited = (changed.configuration.iter()).any(|path| path.ends_with(SETTINGS));
        if self.may_drop_settings && !edited && staged.names.contains(&SETTINGS) {
            let command = login(&format!(
                "echo '{MARK}'; cat \"$HOME/.config/bcode/{SETTINGS}\" 2>/dev/null || :"
            ));
            let answer = remote(provider, machine, &command, &[]).await?;
            let there = answer.rsplit_once(MARK).map(|(_, there)| there.parse());
            let new = read_text(&staged.directory.path().join(SETTINGS))?.parse();
            if let (Some(Ok(there)), Ok(new)) = (there, new) {
                dropped(&there, &new, "", &mut changed.settings);
            }
        }
        Ok(changed)
    }

    /// The files that credentials are put in, as [`sums`] tells them. Nobody knows yet what a command
    /// would give.
    fn credential_sums(&self) -> Result<String, String> {
        let mut all = String::new();
        for credential in &self.credentials {
            let Some(file) = &credential.config.to.file else {
                continue;
            };
            let sum = (credential.value.as_deref()).map_or_else(|| "- -".to_owned(), cksum);
            for file in home_paths("credentials", std::slice::from_ref(file))? {
                let _ = writeln!(all, "k {sum} ./{file}");
            }
        }
        Ok(all)
    }

    /// Give the machine all of this, in place of what it got before. When something of it was changed
    /// there that the user did not agree to lose, it stays, and either
    /// none of the configuration is sent or none of the rest. Returns whether everything was sent.
    pub async fn send(
        &self,
        provider: &Provider<'_>,
        machine: &Machine,
        agreed: &Agreed,
    ) -> Result<bool, String> {
        let put = Put::on(provider, machine)?;
        let staged = self.staged(provider, machine).await?;
        let changed = if *agreed == Agreed::All {
            Changed::default()
        } else {
            let changed = self.changed_from(provider, machine, &staged, &[]).await?;
            changed.without(agreed)
        };
        if changed.configuration.is_empty() && changed.settings.is_empty() {
            let packed = if staged.names.is_empty() {
                Vec::new()
            } else {
                archive(staged.directory.path(), &staged.names).await?
            };
            let command = put.as_ref().map_or_else(
                || configuration_command(&staged.names),
                |put| {
                    let some = if packed.is_empty() { "" } else { "1" };
                    format!("{}put_configuration '{some}'", put.begins())
                },
            );
            let command = login(&command);
            remote(provider, machine, &command, &packed).await?;
        }
        if changed.credentials.is_empty() {
            // On standard input, where no other user of the machine can see it.
            let script = self.script(put.as_ref())?;
            remote(provider, machine, &login("sh -s"), script.as_bytes()).await?;
        }
        if !changed.settings.is_empty() {
            eprintln!(
                "{0}: your settings do not have {1}, so none of Bcode's configuration is sent; \
                 `bcode machine sync {0}` takes that away there",
                machine.name,
                few(&changed.settings),
            );
        }
        for (paths, what) in [
            (&changed.configuration, "none of Bcode's configuration"),
            (
                &changed.credentials,
                "neither credentials nor Git's settings",
            ),
        ] {
            if !paths.is_empty() {
                eprintln!(
                    "{0}: {1} {3} changed there, so {what} {2} sent; `bcode machine sync {0}` \
                     replaces that",
                    machine.name,
                    few(paths),
                    if what.starts_with("none") {
                        "is"
                    } else {
                        "are"
                    },
                    if paths.len() == 1 { "was" } else { "were" },
                );
            }
        }
        Ok(changed == Changed::default())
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

    /// The commands that put credentials and Git's settings in place of the earlier ones. With `put`,
    /// the computer keeps a record of it.
    fn script(&self, put: Option<&Put>) -> Result<String, String> {
        let mut script = put.map_or_else(
            || format!("{DIRECTORY}\n{SIGN_GH_OUT}{REMOVE}{WITHOUT_RECORD}"),
            |put| format!("{}begin_credentials\n", put.begins()),
        );
        let [mut git, mut targets] = [const { String::new() }; 2];
        let [mut variables, mut fish_variables, mut files] = [const { String::new() }; 3];
        if self.name.is_some() || self.email.is_some() {
            git.push_str("[user]\n");
            for (key, value) in [("name", &self.name), ("email", &self.email)] {
                if let Some(value) = value {
                    let _ = writeln!(git, "\t{key} = {}", git_value(value)?);
                }
            }
        }
        if let Some(Github { token, login }) = &self.github {
            write_credential(&mut script, "github", token.as_bytes());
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
            write_credential(&mut script, name, value);
            if let Some(variable) = &config.to.env {
                let file = format!("\"$HOME/.config/bcode/machine/credentials/{name}\"");
                let _ = writeln!(variables, "export {variable}=\"$(cat {file})\"");
                let _ = writeln!(
                    fish_variables,
                    "set -gx {variable} (cat {file} | string collect)"
                );
            }
            if let Some(file) = &config.to.file {
                for file in home_paths("credentials", std::slice::from_ref(file))? {
                    let _ = writeln!(files, "{file}");
                    let file = format!("\"$HOME\"/{}", quote(file));
                    write_file(&mut targets, &file, value, SECRET);
                }
            }
            if let Some(host) = &config.to.git {
                let user = config.to.username.as_deref().unwrap_or("x-access-token");
                git_host(&mut git, host, name, user);
            }
        }
        for (file, text) in [
            // Before them, so that they are taken back though this breaks off.
            ("files", &files),
            ("gitconfig", &git),
            ("environment", &variables),
            ("environment.fish", &fish_variables),
        ] {
            if !text.is_empty() {
                let file = format!("\"$d/{file}\"");
                write_file(&mut script, &file, text.as_bytes(), "");
            }
        }
        script.push_str(&targets);
        if !git.is_empty() {
            script.push_str(INCLUDE);
        }
        if !variables.is_empty() {
            script.push_str(ENVIRONMENT);
        }
        if put.is_some() {
            script.push_str("end_credentials\n");
        }
        Ok(script)
    }
}

/// Take away the credentials and Git settings the machine got, so that it can be copied. Bcode's
/// configuration and other copied files stay.
pub async fn remove(provider: &Provider<'_>, machine: &Machine) -> Result<(), String> {
    let script = Share::default().script(Put::on(provider, machine)?.as_ref())?;
    remote(provider, machine, &login("sh -s"), script.as_bytes())
        .await
        .map(drop)
}

/// Put another GitHub sign-in in place of the one that a machine got, or take it away. Nothing else
/// there changes.
pub async fn swap_github(
    provider: &Provider<'_>,
    machine: &Machine,
    new: Option<&Github>,
) -> Result<(), String> {
    let put = Put::on(provider, machine)?;
    let mut script = put.as_ref().map_or_else(
        || {
            format!(
                "{DIRECTORY}\n{SIGN_GH_OUT}rm -f \"$d/gh\" \"$d/credentials/github\"\n{WITHOUT_RECORD}"
            )
        },
        Put::begins,
    );
    if let Some(Github { token, login }) = new {
        write_credential(&mut script, "github", token.as_bytes());
        script.push_str(&gh_command(token, login.as_deref()));
    } else if put.is_some() {
        script.push_str("undo_github\n");
    }
    remote(provider, machine, &login("sh -s"), script.as_bytes())
        .await
        .map(drop)
}

/// Prints the GitHub sign-in that a machine got.
pub const READ_GITHUB: &str = "cat \"$HOME/.config/bcode/machine/credentials/github\" 2>/dev/null";

/// Takes `gh` its sign-in, when that is the one that the machine got.
const SIGN_GH_OUT: &str = r#"set -e
umask 077
mkdir -p "$d"
hosts="${GH_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/gh}/hosts.yml"
if [ -e "$d/gh" ] && [ -s "$d/credentials/github" ] && grep -qF "$(cat "$d/credentials/github")" "$hosts" 2>/dev/null; then rm -f "$hosts"; fi
"#;

/// Takes back the other earlier credentials, wherever they went.
const REMOVE: &str = r#"if [ -e "$d/files" ]; then while IFS= read -r file; do rm -f "$HOME/$file"; done <"$d/files"; fi
rm -rf "$d/gh" "$d/files" "$d/credentials" "$d/gitconfig" "$d/environment" "$d/environment.fish"
mkdir "$d/credentials"
"#;

/// What the library of the record does otherwise, on a machine that needs none.
const WITHOUT_RECORD: &str = r#"put_here() { mkdir -p "${1%/*}"; rm -f "$1"; cat >"$1"; }
add_lines() {
    if grep -qF "$3" "$1" 2>/dev/null; then return 0; fi
    # Else the first of these would become a part of its last line.
    if [ -s "$1" ] && [ -n "$(tail -c 1 "$1")" ]; then echo >>"$1"; fi
    cat >>"$1"
}
sign_gh_in() { [ -s "$hosts" ] || { mkdir -p "${hosts%/*}"; cat >"$hosts"; : >"$d/gh"; }; }
"#;
/// Says to `put_here` that the file has a secret, outside of where only Bcode has files.
const SECRET: &str = " secret";

/// Git reads a missing file as an empty one, so this line can stay.
const INCLUDE: &str = r#"put_here "$d/git-credential" credentials <<'END'
# Answers Git with the credential $1 and the user name $2.
[ "$3" = get ] || exit 0
printf 'username=%s\npassword=%s\n' "$2" "$(cat "${0%/*}/credentials/$1")"
END
printf '[include]\n\tpath = ~/.config/bcode/machine/gitconfig\n' | add_lines "$HOME/.gitconfig" include bcode/machine/gitconfig
"#;

/// Login shells read these, and with them what an agent starts.
const ENVIRONMENT: &str = r#"line='[ ! -r "$HOME/.config/bcode/machine/environment" ] || . "$HOME/.config/bcode/machine/environment"'
for f in .profile .bash_profile .bash_login .zshenv; do
  case "$f" in .profile) ;; .zshenv) [ -e "$HOME/$f" ] || command -v zsh >/dev/null || continue ;; *) [ -e "$HOME/$f" ] || continue ;; esac
  printf '\n%s\n' "$line" | add_lines "$HOME/$f" environment bcode/machine/environment
done
if command -v fish >/dev/null; then
  echo 'test -r "$HOME/.config/bcode/machine/environment.fish"; and source "$HOME/.config/bcode/machine/environment.fish"' | put_here "$HOME/.config/fish/conf.d/bcode-machine.fish" credentials
fi
"#;

fn write_credential(script: &mut String, name: &str, value: &[u8]) {
    write_file(script, &format!("\"$d/credentials/{name}\""), value, "");
}

/// Write a file there, which a shell reads as `file`.
fn write_file(script: &mut String, file: &str, text: &[u8], secret: &str) {
    let text = base64::engine::general_purpose::STANDARD.encode(text);
    let _ = writeln!(
        script,
        "printf %s '{text}' | base64 -d | put_here {file} credentials{secret}"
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
    format!("printf %s '{hosts}' | base64 -d | sign_gh_in\n")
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

/// Bcode's settings for a machine with this configuration: the user's, with the files that the
/// machine is to have merged over them.
fn settings(config: &MachinesConfig, overrides: &ConfigLoadOverrides) -> Result<Value, String> {
    let mut settings = if config.inherits() {
        bcode_config_layers::load_raw_layers::<bcode_config_layers::LayersError>(
            &bcode_config::user_config_paths(),
            overrides,
            |_, _| Ok(()),
        )
        .map_err(|error| error.to_string())?
        .value
    } else {
        Value::Table(Table::new())
    };
    for path in &config.config {
        let path = config::local_path(path)?;
        let text = read_text(&path)?;
        let layer: Table = text
            .parse()
            .map_err(|error| format!("{}: {error}", path.display()))?;
        bcode_config::merge_config_values(&mut settings, Value::Table(layer));
    }
    if let Value::Table(settings) = &mut settings {
        let broker_url = config.broker.as_ref().map(|broker| broker.url.as_str());
        only_portable(settings, broker_url);
    }
    Ok(settings)
}

/// The settings that a machine gets only because of what was given for this invocation, as TOML.
/// `usual` is what its configuration is without that.
pub fn given(config: &MachinesConfig, usual: &MachinesConfig) -> Result<String, String> {
    given_by(&config::overrides(), config, usual)
}

fn given_by(
    overrides: &ConfigLoadOverrides,
    config: &MachinesConfig,
    usual: &MachinesConfig,
) -> Result<String, String> {
    let with = settings(config, overrides)?;
    let without = settings(usual, &ConfigLoadOverrides::default())?;
    let (Value::Table(with), Value::Table(without)) = (with, without) else {
        return Ok(String::new());
    };
    toml::to_string(&added(with, &without)).map_err(|error| error.to_string())
}

/// What is in the first of these and not the same in the second.
fn added(with: Table, without: &Table) -> Table {
    let each = with.into_iter().filter_map(|(name, value)| {
        let value = match (value, without.get(&name)) {
            (value, Some(before)) if value == *before => return None,
            (Value::Table(value), Some(Value::Table(before))) => Value::Table(added(value, before)),
            (value, _) => value,
        };
        Some((name, value))
    });
    each.collect()
}

/// Name the settings in this TOML by their keys, without any value.
pub fn setting_names(settings: &str) -> Vec<String> {
    fn add(table: &Table, above: &str, names: &mut Vec<String>) {
        for (name, value) in table {
            let path = key_path(above, name);
            match value {
                Value::Table(inner) if !inner.is_empty() => add(inner, &format!("{path}."), names),
                _ => names.push(path),
            }
        }
    }
    let mut names = Vec::new();
    if let Ok(table) = settings.parse() {
        add(&table, "", &mut names);
    }
    names
}

pub fn key_path(above: &str, name: &str) -> String {
    if name.contains(|letter: char| !letter.is_alphanumeric() && letter != '_' && letter != '-') {
        format!("{above}\"{name}\"")
    } else {
        format!("{above}{name}")
    }
}

/// Name the settings there that are not among the `new` ones, or lose a part of their list.
fn dropped(there: &Table, new: &Table, above: &str, names: &mut Vec<String>) {
    for (name, value) in there {
        let path = key_path(above, name);
        match (value, new.get(name)) {
            (Value::Table(there), Some(Value::Table(new))) => {
                dropped(there, new, &format!("{path}."), names);
            }
            (Value::Array(there), Some(Value::Array(new)))
                if there.iter().all(|one| new.contains(one)) => {}
            (_, None) | (Value::Array(_), Some(_)) => names.push(format!("the setting {path}")),
            _ => {}
        }
    }
}

/// The machine's settings, with `layers` merged over them, and what is beside them.
fn configuration(
    config: &MachinesConfig,
    more: &[String],
    layers: &[&str],
) -> Result<Option<Configuration>, String> {
    let mut settings = settings(config, &config::overrides())?;
    for layer in layers {
        let layer: Table = layer
            .parse()
            .map_err(|error| format!("the settings that it was created with: {error}"))?;
        bcode_config::merge_config_values(&mut settings, Value::Table(layer));
    }
    let mut entries = Vec::new();
    if config.inherits() {
        let directory = bcode_config::default_config_dir();
        entries.extend(
            CONFIGURATION
                .iter()
                .map(|name| directory.join(name))
                .filter(|path| path.exists()),
        );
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

/// Leave out what is about this computer: its machines, where it keeps state, and any host-local
/// feedback credentials. When `bcode.feedback.remote` points at the machine's broker, rewrite
/// `device` to the machine's own broker identity file; otherwise remove the `remote` table so the
/// machine cleanly falls back to its local feedback store instead of failing with missing auth.
fn only_portable(settings: &mut Table, broker_url: Option<&str>) {
    settings.remove("state");
    if let Some(Value::Table(plugins)) = settings.get_mut("plugins")
        && let Some(Value::Table(config)) = plugins.get_mut("config")
    {
        config.remove("bcode.machines");
        if let Some(Value::Table(feedback)) = config.get_mut("bcode.feedback") {
            feedback.remove("machine");
            let matches_broker = feedback
                .get("remote")
                .and_then(Value::as_table)
                .and_then(|remote| remote.get("url"))
                .and_then(Value::as_str)
                .zip(broker_url)
                .is_some_and(|(remote_url, b_url)| same_origin(remote_url, b_url));
            if matches_broker {
                if let Some(Value::Table(remote)) = feedback.get_mut("remote") {
                    // Never copy owner bearer tokens or host-only token files onto remote machines.
                    remote.remove("token");
                    remote.remove("token_file");
                    remote.insert(
                        "device".to_owned(),
                        Value::String("~/.config/bcode/auth-broker-device.json".to_owned()),
                    );
                }
            } else {
                // Without a matching broker credential, leaving `remote.url` without valid auth
                // would cause every feedback operation on the machine to fail with invalid_request.
                feedback.remove("remote");
            }
        }
    }
}

/// Canonicalize a feedback/broker origin URL (scheme + lowercase host + non-default port),
/// matching `RemoteFeedbackClient::validate_origin`.
fn canonical_origin(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw.trim()).ok()?;
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "[::1]"));
    let secure = url.scheme() == "https" || (url.scheme() == "http" && loopback);
    if !secure
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

/// Whether two URLs share the same canonical origin (normalizing case, default ports, and trailing
/// slashes).
pub fn same_origin(left: &str, right: &str) -> bool {
    matches!(
        (canonical_origin(left), canonical_origin(right)),
        (Some(l), Some(r)) if l == r
    )
}

/// Whether the user's configured `[plugins.config."bcode.feedback".remote].url` points at
/// `broker_url`.
pub fn feedback_remote_matches_broker(broker_url: &str) -> bool {
    let Ok(layers) = bcode_config_layers::load_raw_layers::<bcode_config_layers::LayersError>(
        &bcode_config::user_config_paths(),
        &config::overrides(),
        |_, _| Ok(()),
    ) else {
        return false;
    };
    layers
        .value
        .get("plugins")
        .and_then(|v| v.get("config"))
        .and_then(|v| v.get("bcode.feedback"))
        .and_then(|v| v.get("remote"))
        .and_then(|v| v.get("url"))
        .and_then(Value::as_str)
        .is_some_and(|url| same_origin(url, broker_url))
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

/// The machine's home directory.
fn home_there(answer: &str) -> Option<&str> {
    let (_, answer) = answer.rsplit_once(MARK)?;
    let home = answer.trim_start_matches('\n').lines().next()?;
    home.starts_with('/').then(|| home.trim_end_matches('/'))
}

/// Some of these paths, for one line.
fn few(paths: &[String]) -> String {
    let (first, more) = paths.split_at(paths.len().min(3));
    let first: Vec<_> = first.iter().map(|path| printable(path)).collect();
    let more = match more.len() {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    format!("{}{more}", first.join(", "))
}

/// The checksum and the size of this, as the program `cksum` tells them. Every machine has that.
fn cksum(data: &[u8]) -> String {
    let add = |crc: u32, byte: u8| {
        (0..8).fold(crc ^ (u32::from(byte) << 24), |crc, _| {
            (crc << 1) ^ if crc >> 31 == 1 { 0x04C1_1DB7 } else { 0 }
        })
    };
    let crc = data.iter().fold(0, |crc, byte| add(crc, *byte));
    let size = data.len().to_le_bytes();
    let used = size.iter().rposition(|byte| *byte != 0);
    let size = &size[..used.map_or(0, |last| last + 1)];
    let crc = !size.iter().fold(crc, |crc, byte| add(crc, *byte));
    format!("{crc} {}", data.len())
}

/// The checksums of all files below these names in a directory, after a word for what they are.
fn sums(kind: &str, directory: &Path, names: &[&str]) -> Result<String, String> {
    let mut all = String::new();
    for name in names {
        let entry = directory.join(name);
        walk(&entry, Path::new(name), DEPTH, &mut |path, file| {
            let sum = cksum(&fs::read(file)?);
            let _ = writeln!(all, "{kind} {sum} ./{}", path.display());
            Ok(())
        })
        .map_err(|error| format!("could not read {}: {error}", entry.display()))?;
    }
    Ok(all)
}

/// Reads what is to be sent, in lines of [`sums`]. Prints what exists of that, or was sent before,
/// and is neither as it was sent nor as it is to be, after the word for what it is. Instructions
/// that were not sent stay in front of those that are.
const CHANGED: &str = r#"d="$HOME/.config/bcode/machine"
c="$HOME/.config/bcode"
LC_ALL=C; export LC_ALL
t=$(mktemp -d) && cd || exit 1
trap 'rm -rf "$t"' EXIT
cat >"$t/wanted"
wanted() { sed -n "s/^$1 //p" "$t/wanted"; }
paths() { wanted "$1" | sed 's/^[^ ]* [^ ]* //'; }
changed() {
    { echo -; cat "$3" 2>/dev/null; wanted "$1"; } >"$t/known"
    (cd "$2" 2>/dev/null && sort -u | while IFS= read -r f; do [ ! -f "$f" ] || cksum "$f"; done) |
        grep -vxF -f "$t/known" | sed "s/^[0-9]* [0-9]* /$1 /"
}
echo '--- machine ---'
{
    cat "$d/config-sums"
    [ ! -e "$d/config-sum" ] || echo "$(cat "$d/config-sum") ./bcode.toml"
} >"$t/sums" 2>/dev/null
own=./AGENTS.md
{
    if [ -e "$d/config-files" ]; then while IFS= read -r name; do
        [ "$name" != AGENTS.md ] || own=
        (cd "$c" && find "./$name" ! -type d 2>/dev/null)
    done <"$d/config-files"; fi
    paths c | grep -vxF "${own:--}"
} | changed c "$c" "$t/sums"
{ [ ! -e "$d/files" ] || sed 's/^/.\//' "$d/files"; paths k; } | while IFS= read -r f; do
    for one in "$d/credentials"/*; do ! cmp -s "$one" "$f" || continue 2; done
    printf '%s\n' "$f"
done | changed k "$HOME" /dev/null
paths h | changed h "$HOME" "$d/home-sums"
hosts="${GH_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/gh}/hosts.yml"
if [ -e "$d/gh" ] && [ -s "$d/credentials/github" ] && grep -qF "$(cat "$d/credentials/github")" "$hosts" 2>/dev/null &&
    grep 'oauth_token:' "$hosts" | grep -qvF "$(cat "$d/credentials/github")"; then echo "k $hosts"; fi
exit 0
"#;

/// What [`CHANGED`] printed, with whole paths.
fn changed_there(answer: &str) -> Option<Changed> {
    let (_, answer) = answer.rsplit_once(MARK)?;
    let mut changed = Changed::default();
    for line in answer.lines().filter(|line| !line.is_empty()) {
        let (kind, path) = line.split_once(' ')?;
        let below = |directory: &str| {
            (path.strip_prefix("./"))
                .map_or_else(|| path.to_owned(), |path| format!("{directory}/{path}"))
        };
        match kind {
            "c" => changed.configuration.push(below("~/.config/bcode")),
            "k" => changed.credentials.push(below("~")),
            "h" => changed.files.push(below("~")),
            _ => return None,
        }
    }
    Some(changed)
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
    if !names.is_empty() {
        let paths: Vec<_> = names.iter().map(|name| format!("./{name}")).collect();
        let _ = writeln!(
            unpack,
            "find {} ! -type d -exec cksum {{}} + >\"$d/config-sums\"",
            paths.join(" ")
        );
    }
    format!(
        r#"set -e
{DIRECTORY}
umask 077
mkdir -p "$d"
cd "$HOME/.config/bcode"
if [ -e bcode.toml ] && {{ {settings} || [ -e "$d/config-sum" ]; }} && [ "$(cksum <bcode.toml)" != "$(cat "$d/config-sum" 2>/dev/null)" ]; then
    n=; while [ -e "bcode.toml.replaced$n" ]; do n=$((${{n:-1}} + 1)); done
    mv bcode.toml "bcode.toml.replaced$n"
fi
if [ -e "$d/config-files" ]; then while IFS= read -r name; do chmod -R u+w "./$name" 2>/dev/null || :; rm -rf "./$name"; done <"$d/config-files"; fi
rm -f "$d/config-files" "$d/config-sum" "$d/config-sums" "$d/own.md"
if [ -e "$d/AGENTS.md" ] || [ -L "$d/AGENTS.md" ]; then mv -f "$d/AGENTS.md" AGENTS.md; fi
{unpack}"#
    )
}

#[cfg(all(test, unix))]
#[path = "share_tests.rs"]
mod tests;
